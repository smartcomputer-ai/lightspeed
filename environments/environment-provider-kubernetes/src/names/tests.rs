use std::collections::VecDeque;

use futures_util::FutureExt;
use tokio::time::advance;

use super::*;

/// Gives the prepared answers one after the other, and none after that.
#[derive(Default)]
struct Answers(Mutex<VecDeque<Vec<&'static str>>>);

#[async_trait::async_trait]
impl Resolver for Answers {
    async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
        match self.0.lock().unwrap().pop_front() {
            Some(answer) => Ok(answer.iter().map(|a| a.parse().unwrap()).collect()),
            None => Err(io::ErrorKind::NotFound.into()),
        }
    }
}

fn names(answers: &[&[&'static str]]) -> Names {
    let answers = answers.iter().map(|a| a.to_vec()).collect();
    Names::new(Arc::new(Answers(Mutex::new(answers))))
}

fn found(addresses: &[&str]) -> Lookup {
    Lookup::Addresses(addresses.iter().map(|a| a.parse().unwrap()).collect())
}

#[tokio::test(start_paused = true)]
async fn addresses_appear_change_and_disappear_after_a_while() {
    let names = names(&[
        &["10.0.0.1"],
        &["10.0.0.1"],
        &["10.0.0.2"],
        &["10.0.0.1"],
        &["10.0.0.2"],
        &["10.0.0.2"],
    ]);
    assert_eq!(names.look_up("a.b", &[]), Lookup::Pending);
    assert!(names.refresh("a.b").await);
    assert_eq!(names.look_up("a.b", &[]), found(&["10.0.0.1"]));
    assert!(!names.refresh("a.b").await);
    // An answer that rotates closes nothing.
    let both = found(&["10.0.0.1", "10.0.0.2"]);
    assert!(names.refresh("a.b").await);
    for _ in 0..2 {
        advance(KEEP_MISSING / 2).await;
        assert!(!names.refresh("a.b").await);
        assert_eq!(names.look_up("a.b", &[]), both);
    }
    advance(KEEP_MISSING).await;
    assert!(names.refresh("a.b").await);
    assert_eq!(names.look_up("a.b", &[]), found(&["10.0.0.2"]));
    // No answer closes what is open much later.
    advance(KEEP_UNANSWERED).await;
    assert!(!names.refresh("a.b").await);
    advance(Duration::from_secs(1)).await;
    assert!(names.refresh("a.b").await);
    assert_eq!(names.look_up("a.b", &[]), Lookup::Unknown);
}

#[tokio::test(start_paused = true)]
async fn addresses_from_before_a_restart_count_until_the_first_answers() {
    let earlier = ["10.0.0.1".parse().unwrap()];
    let names = names(&[&["10.0.0.2"], &["10.0.0.2"]]);
    assert_eq!(names.look_up("a.b", &earlier), found(&["10.0.0.1"]));
    assert!(names.refresh("a.b").await);
    assert_eq!(names.look_up("a.b", &[]), found(&["10.0.0.1", "10.0.0.2"]));
    advance(KEEP_MISSING + REFRESH).await;
    assert!(names.refresh("a.b").await);
    assert_eq!(names.look_up("a.b", &[]), found(&["10.0.0.2"]));
}

#[tokio::test(start_paused = true)]
async fn names_are_due_regularly_and_new_ones_first() {
    let names = names(&[&["10.0.0.1"], &["10.0.0.1"], &["10.0.0.1"]]);
    names.look_up("old.example", &[]);
    assert_eq!(names.due().await, "old.example");
    // Not twice at the same time.
    assert!(names.due().now_or_never().is_none());
    names.refresh("old.example").await;
    let start = Instant::now();
    assert_eq!(names.due().await, "old.example");
    assert_eq!(start.elapsed(), REFRESH);
    names.refresh("old.example").await;
    advance(REFRESH * 2).await;
    names.look_up("new.example", &[]);
    assert_eq!(names.due().await, "new.example");
    names.forget("old.example");
    assert!(names.due().now_or_never().is_none());
    assert!(!names.refresh("old.example").await);
}

#[tokio::test(start_paused = true)]
async fn a_slow_answer_counts_as_none_and_a_huge_one_is_cut() {
    struct Never;
    #[async_trait::async_trait]
    impl Resolver for Never {
        async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
            std::future::pending().await
        }
    }
    let slow = Names::new(Arc::new(Never));
    slow.look_up("a.b", &[]);
    assert!(slow.refresh("a.b").await);
    assert_eq!(slow.look_up("a.b", &[]), Lookup::Unknown);

    struct Many;
    #[async_trait::async_trait]
    impl Resolver for Many {
        async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
            Ok((0..1000u32).map(|n| IpAddr::V4(n.into())).collect())
        }
    }
    let many = Names::new(Arc::new(Many));
    many.look_up("a.b", &[]);
    many.refresh("a.b").await;
    let Lookup::Addresses(addresses) = many.look_up("a.b", &[]) else {
        panic!("no addresses")
    };
    assert_eq!(addresses.len(), MAX_ADDRESSES);
}
