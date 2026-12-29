//! Persisted spawn records: which process groups an earlier daemon
//! instance owned.
//!
//! A record names a group by its id, its leader's start time, its session
//! and the boot it ran in. After a restart in the same boot, a group that
//! still matches its record is the earlier instance's. Nobody can reach its
//! command any more, so the next instance ends it ([`end_groups`]). Only
//! what a process left behind after its natural exit goes on.
//!
//! A group id cannot be reused while the group has members. Once it is
//! empty, another program may get the id. A live leader must therefore match
//! the recorded start time, and a group without its leader the recorded
//! session.

use environment_protocol::ids::DaemonInstanceId;
use serde::{Deserialize, Serialize};

use crate::process_group::{self, Group};

/// How long [`end_groups`] waits for the groups it killed.
#[cfg(not(windows))]
const END_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SpawnRecord {
    pub pgid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leader_start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    pub daemon_instance_id: DaemonInstanceId,
    /// The root of this process exited by itself, and what it left running
    /// may go on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub kept: bool,
}

impl SpawnRecord {
    /// A record of `group`, spawned by this daemon instance.
    pub fn new(group: Group, instance_id: &DaemonInstanceId) -> Self {
        Self {
            pgid: group.pgid,
            leader_start_time: group.leader_start_time,
            #[cfg(not(windows))]
            session_id: process_group::session_id(group.pgid),
            #[cfg(windows)]
            session_id: None,
            boot_id: process_group::boot_id(),
            daemon_instance_id: instance_id.clone(),
            kept: false,
        }
    }

    /// The recorded group.
    #[cfg(not(windows))]
    pub fn group(&self) -> Group {
        Group {
            pgid: self.pgid,
            leader_start_time: self.leader_start_time,
        }
    }

    /// The record was written in `boot`, the current boot.
    #[cfg(not(windows))]
    pub fn same_boot(&self, boot: Option<&str>) -> bool {
        boot.is_some() && self.boot_id.as_deref() == boot
    }

    /// The recorded group still has live members, and they are the recorded
    /// group's. Only meaningful for a record of the current boot.
    #[cfg(not(windows))]
    pub fn group_survives(&self) -> bool {
        let members = process_group::group_members(self.pgid);
        let Some((member, _)) = members.first() else {
            return false;
        };
        match process_group::process_start_time(self.pgid) {
            Some(started) => self.leader_start_time == Some(started),
            None => {
                self.session_id.is_some() && process_group::session_id(*member) == self.session_id
            }
        }
    }
}

/// Kills the groups of `records` that still run in this boot, and returns
/// once they are gone or [`END_TIMEOUT`] passed: work that is started next
/// may need their ports and files.
#[cfg(not(windows))]
pub(crate) fn end_groups(records: &[SpawnRecord]) {
    if records.is_empty() {
        return;
    }
    let boot = process_group::boot_id();
    let mut ending: Vec<&SpawnRecord> = records
        .iter()
        .filter(|record| record.same_boot(boot.as_deref()))
        .collect();
    let deadline = std::time::Instant::now() + END_TIMEOUT;
    loop {
        ending.retain(|record| {
            // After an upgrade in place, the roots are children of this very
            // process, and nobody else collects them.
            process_group::reap_child(record.pgid);
            let survives = record.group_survives();
            if survives {
                process_group::signal_group(record.pgid, process_group::GroupSignal::Kill);
            }
            survives
        });
        if ending.is_empty() {
            return;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    for record in ending {
        eprintln!(
            "lightspeed-envd: process group {} of an earlier instance does not end",
            record.pgid
        );
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    fn sleeper(script: &str) -> tokio::process::Child {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", script]).kill_on_drop(true);
        process_group::spawn_in_own_group(&mut command);
        command.spawn().expect("spawn")
    }

    fn record_of(child: &tokio::process::Child) -> SpawnRecord {
        let instance = DaemonInstanceId::new("envd_test").unwrap();
        SpawnRecord::new(Group::capture(child.id().expect("pid")), &instance)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_live_group_survives_and_a_reused_leader_does_not() {
        // Keep the group to one child: reaping a shell does not wait for its
        // descendants to exit or for their zombies to be reaped on Linux.
        let mut child = sleeper("exec sleep 30");
        let record = record_of(&child);
        assert!(record.same_boot(process_group::boot_id().as_deref()));
        assert!(!record.same_boot(None));
        assert!(record.group_survives());

        let reused = SpawnRecord {
            leader_start_time: record.leader_start_time.map(|started| started + 1),
            ..record.clone()
        };
        assert!(
            !reused.group_survives(),
            "another process with the same pid"
        );
        end_groups(&[reused]);
        assert!(record.group_survives(), "the other process was left alone");

        process_group::signal_group(record.pgid, process_group::GroupSignal::Kill);
        child.wait().await.expect("wait");
        assert!(!record.group_survives());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_group_without_its_leader_is_told_apart_by_its_session() {
        let mut child = sleeper("sleep 30 & exit 0");
        let record = record_of(&child);
        child.wait().await.expect("wait");
        assert!(record.group_survives());
        for other in [None, record.session_id.map(|session| session + 1)] {
            let other = SpawnRecord {
                session_id: other,
                ..record.clone()
            };
            end_groups(&[other]);
            assert!(record.group_survives(), "a group of another session");
        }
        end_groups(std::slice::from_ref(&record));
        assert!(!record.group_survives(), "ended before the call returned");
    }

    /// After an upgrade in place, the new daemon is still the parent of what
    /// the earlier one started.
    #[test]
    fn ended_children_are_collected() {
        use std::os::unix::process::CommandExt as _;

        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn");
        let instance = DaemonInstanceId::new("envd_test").unwrap();
        end_groups(&[SpawnRecord::new(Group::capture(child.id()), &instance)]);
        assert_eq!(
            child.try_wait().unwrap_err().raw_os_error(),
            Some(rustix::io::Errno::CHILD.raw_os_error()),
            "nothing is left to wait for"
        );
    }

    #[test]
    fn records_of_an_earlier_daemon_are_still_read() {
        let record: SpawnRecord = serde_json::from_str(
            r#"{"pgid":7,"leaderStartTime":1,"bootId":"b","daemonInstanceId":"envd_a"}"#,
        )
        .unwrap();
        assert_eq!((record.session_id, record.kept), (None, false));
        assert!(!serde_json::to_string(&record).unwrap().contains("kept"));
    }
}
