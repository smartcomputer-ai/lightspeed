//! The addresses of the names that restricted machines may reach. A
//! NetworkPolicy knows only addresses, so each name is looked up again and
//! again, apart from all other work.

use std::{
    collections::{BTreeMap, HashMap},
    io,
    net::IpAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    sync::Notify,
    time::{Instant, sleep_until, timeout},
};

pub(crate) const REFRESH: Duration = Duration::from_secs(30);
/// Many services answer with other addresses each time. Those that a machine
/// is connected to stay open for a while.
const KEEP_MISSING: Duration = Duration::from_secs(10 * 60);
/// No answer says nothing about the addresses, so they stay longer.
const KEEP_UNANSWERED: Duration = Duration::from_secs(60 * 60);
const TIMEOUT: Duration = Duration::from_secs(5);
/// Whoever answers for a name must not fill the policies.
const MAX_ADDRESSES: usize = 256;

#[async_trait::async_trait]
pub trait Resolver: Send + Sync + 'static {
    /// The addresses of a full name, without a final dot.
    async fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>>;
}

/// The name servers of the operator's Pod.
pub struct SystemResolver;

#[async_trait::async_trait]
impl Resolver for SystemResolver {
    async fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        // The final dot keeps the search domains of the Pod out of it.
        let found = tokio::net::lookup_host((format!("{name}."), 0)).await?;
        Ok(found.map(|address| address.ip()).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Lookup {
    /// Not answered yet.
    Pending,
    /// At least one, in ascending order.
    Addresses(Vec<IpAddr>),
    /// Answered without an address, or not at all.
    Unknown,
}

struct Entry {
    /// Each address with the last time it was part of an answer.
    seen: BTreeMap<IpAddr, Instant>,
    asked: bool,
    /// `None` while it is being looked up.
    due: Option<Instant>,
}

impl Entry {
    fn lookup(&self) -> Lookup {
        if !self.seen.is_empty() {
            Lookup::Addresses(self.seen.keys().copied().collect())
        } else if self.asked {
            Lookup::Unknown
        } else {
            Lookup::Pending
        }
    }
}

pub(crate) struct Names {
    resolver: Arc<dyn Resolver>,
    table: Mutex<HashMap<String, Entry>>,
    added: Notify,
}

impl Names {
    pub(crate) fn new(resolver: Arc<dyn Resolver>) -> Self {
        Self {
            resolver,
            table: Mutex::default(),
            added: Notify::new(),
        }
    }

    /// What is known about a name, which is followed from now on. `earlier`
    /// are addresses from before a restart; they count until the first
    /// answers, so that a restart cuts no connection.
    pub(crate) fn look_up(&self, name: &str, earlier: &[IpAddr]) -> Lookup {
        let mut table = self.table.lock().unwrap();
        if let Some(entry) = table.get(name) {
            return entry.lookup();
        }
        let now = Instant::now();
        let entry = Entry {
            seen: earlier.iter().map(|address| (*address, now)).collect(),
            asked: false,
            due: Some(now),
        };
        let lookup = entry.lookup();
        table.insert(name.to_owned(), entry);
        self.added.notify_one();
        lookup
    }

    pub(crate) fn forget(&self, name: &str) {
        self.table.lock().unwrap().remove(name);
    }

    /// Wait for the next name to look up. New ones go first.
    pub(crate) async fn due(&self) -> String {
        loop {
            let next = {
                let mut table = self.table.lock().unwrap();
                let next = table
                    .iter_mut()
                    .filter_map(|(name, entry)| Some(((entry.asked, entry.due?), name, entry)))
                    .filter(|((asked, due), ..)| !asked || *due <= Instant::now())
                    .min_by(|(a, ..), (b, ..)| a.cmp(b));
                if let Some((_, name, entry)) = next {
                    entry.due = None;
                    return name.clone();
                }
                table.values().filter_map(|entry| entry.due).min()
            };
            tokio::select! {
                _ = self.added.notified() => {}
                _ = async {
                    match next {
                        Some(at) => sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }

    /// Ask for a name that is due. True if this changed what is known.
    pub(crate) async fn refresh(&self, name: &str) -> bool {
        let answer = match timeout(TIMEOUT, self.resolver.resolve(name)).await {
            Ok(Ok(addresses)) => addresses,
            Ok(Err(_)) | Err(_) => Vec::new(),
        };
        let mut table = self.table.lock().unwrap();
        let Some(entry) = table.get_mut(name) else {
            return false;
        };
        let before = entry.lookup();
        let now = Instant::now();
        let keep = if answer.is_empty() {
            KEEP_UNANSWERED
        } else {
            KEEP_MISSING
        };
        entry
            .seen
            .extend(answer.into_iter().map(|address| (address, now)));
        entry.seen.retain(|_, last| now - *last <= keep);
        while entry.seen.len() > MAX_ADDRESSES {
            let oldest = entry.seen.iter().min_by_key(|(_, last)| **last);
            let oldest = *oldest.expect("not empty").0;
            entry.seen.remove(&oldest);
        }
        entry.asked = true;
        entry.due = Some(now + REFRESH);
        entry.lookup() != before
    }
}

#[cfg(test)]
mod tests;
