// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! iptables refusing the user Temps runs as.
//!
//! A Temps that does not run as root needs two things for iptables. One is
//! `CAP_NET_ADMIN`, and `CAP_NET_RAW` for `iptables-legacy`, which talks to
//! the kernel through a raw socket. The other is [`XTABLES_LOCK`]:
//! `iptables-legacy` takes that lock before anything else, and creates its
//! file readable by root only.
//!
//! Without them every firewall step fails for the same reason, so the reason
//! and its fix are told once, here, and the steps log only what else went
//! wrong. Another lock file (`XTABLES_LOCKFILE`) is no fix: Docker and Temps
//! would then no longer wait for each other. The file's group may read it
//! instead, which is all that taking the lock needs.

use std::collections::BTreeSet;
use std::fmt::Display;
use std::sync::Mutex;

use tracing::{debug, warn};

/// The lock every program that changes the firewall through iptables shares.
pub const XTABLES_LOCK: &str = "/run/xtables.lock";

/// The capabilities iptables needs, with their bit in `CapEff`.
const CAPABILITIES: [(&str, u32); 2] = [("CAP_NET_ADMIN", 12), ("CAP_NET_RAW", 13)];

/// What the user Temps runs as lacks to use iptables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Missing {
    Lock,
    Capabilities,
}

/// The user this process runs as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessUser {
    uid: u32,
    gid: u32,
    capabilities: u64,
}

impl ProcessUser {
    /// From `/proc/self/status`: the effective IDs and capabilities.
    fn parse(status: &str) -> Option<Self> {
        let field = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
        };
        // Real, effective, saved and filesystem ID.
        let effective = |name: &str| field(name)?.split_whitespace().nth(1)?.parse().ok();
        Some(Self {
            uid: effective("Uid")?,
            gid: effective("Gid")?,
            capabilities: u64::from_str_radix(field("CapEff")?.trim(), 16).ok()?,
        })
    }

    fn missing_capabilities(&self) -> Vec<&'static str> {
        CAPABILITIES
            .iter()
            .filter(|(_, bit)| self.capabilities & (1 << bit) == 0)
            .map(|(name, _)| *name)
            .collect()
    }

    /// What `reason`, as iptables printed it, says this user lacks. `None`
    /// for any other failure, and for root, whom iptables refuses for
    /// reasons this module's fix does not touch.
    fn refused(&self, reason: &str) -> Option<Missing> {
        if self.uid == 0 {
            None
        } else if reason.contains(&format!(
            "can't open lock file {XTABLES_LOCK}: Permission denied"
        )) {
            Some(Missing::Lock)
        } else if reason.contains("Permission denied (you must be root)")
            && !self.missing_capabilities().is_empty()
        {
            Some(Missing::Capabilities)
        } else {
            None
        }
    }

    /// What the operator has to run for iptables to accept this user.
    fn fix(&self, lock: bool) -> String {
        let mut steps = Vec::new();
        if lock {
            let file = "/etc/tmpfiles.d/temps-xtables-lock.conf";
            steps.push(format!(
                "let Temps open the lock, now and after every boot: `echo 'f {XTABLES_LOCK} 0640 \
                 root {gid} -' | sudo tee {file} && sudo systemd-tmpfiles --create {file}`",
                gid = self.gid
            ));
        }
        if !self.missing_capabilities().is_empty() {
            let all = CAPABILITIES.map(|(name, _)| name).join(" ");
            steps.push(format!(
                "give Temps the capabilities iptables needs: add `AmbientCapabilities={all}` \
                 under [Service] (`sudo systemctl edit temps`), then `sudo systemctl restart temps`"
            ));
        }
        steps.join("; and ")
    }
}

/// What the operator was told about already.
#[derive(Debug, Default)]
struct Told(BTreeSet<Missing>);

impl Told {
    /// Split a firewall pass' failures: the ones that are not about the user
    /// Temps runs as, and what to tell the operator about the ones that are,
    /// unless they were told.
    fn split<R: Display>(
        &mut self,
        user: &ProcessUser,
        failed: Vec<(&'static str, R)>,
    ) -> (Vec<(&'static str, R)>, Option<String>) {
        let mut found = BTreeSet::new();
        let mut others = Vec::new();
        for (backend, reason) in failed {
            let text = reason.to_string();
            match user.refused(&text) {
                Some(missing) => {
                    debug!(backend, reason = %text, "iptables refuses the user Temps runs as");
                    found.insert(missing);
                }
                None => others.push((backend, reason)),
            }
        }
        let news = !found.is_subset(&self.0);
        self.0.extend(&found);
        if !self.0.is_empty() && !user.missing_capabilities().is_empty() {
            // The fix names them, whether or not iptables got that far.
            self.0.insert(Missing::Capabilities);
        }
        let fix = news.then(|| user.fix(self.0.contains(&Missing::Lock)));
        (others, fix)
    }
}

/// The user this process runs as. `None` without `/proc`: not Linux, where no
/// firewall is touched.
#[cfg(not(test))]
fn process_user() -> Option<ProcessUser> {
    ProcessUser::parse(&std::fs::read_to_string("/proc/self/status").ok()?)
}

/// The firewall steps are tested as a service user, whoever runs the tests.
#[cfg(test)]
fn process_user() -> Option<ProcessUser> {
    Some(tests::service_user(tests::ALL))
}

static TOLD: Mutex<Told> = Mutex::new(Told(BTreeSet::new()));

/// Take out of a firewall pass' failures (backend and reason) what iptables
/// refused because of the user Temps runs as, tell the operator about that
/// once per run whichever step meets it first, and return the rest for the
/// step to log.
pub(crate) fn tell_refusals<R: Display>(failed: Vec<(&'static str, R)>) -> Vec<(&'static str, R)> {
    if failed.is_empty() {
        return failed;
    }
    let Some(user) = process_user() else {
        return failed;
    };
    let (others, fix) = TOLD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .split(&user, failed);
    if let Some(fix) = fix {
        warn!(
            uid = user.uid,
            gid = user.gid,
            fix = %fix,
            "Temps cannot read or change this host's firewall rules: it does not run as root, and \
             iptables refuses its user. On a host whose firewall drops inbound traffic, containers \
             cannot reach Temps' DNS resolver, internal names or PostgreSQL HA endpoints, and nodes \
             cannot reach each other over the WireGuard mesh. This is said once per start"
        );
    }
    others
}

/// Remember `failure`, what a firewall step has to log after a pass, in
/// `last`, and return whether that is news. `unfinished` says whether the pass
/// left anything to retry: one with nothing to log can still have been refused
/// (told once, above), which is no recovery from the failure before it.
pub fn note_failure<F: PartialEq>(
    last: &mut Option<F>,
    failure: Option<F>,
    unfinished: bool,
) -> bool {
    if failure == *last || (failure.is_none() && unfinished) {
        return false;
    }
    *last = failure;
    true
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const LOCK: &str =
        "exit status Some(4): Fatal: can't open lock file /run/xtables.lock: \
                        Permission denied";
    const NOT_ROOT: &str =
        "exit status Some(4): iptables v1.8.9 (nf_tables): Could not fetch rule \
                            set generation id: Permission denied (you must be root)";
    const LOCK_FIX: &str = "`echo 'f /run/xtables.lock 0640 root 997 -' | sudo tee \
                            /etc/tmpfiles.d/temps-xtables-lock.conf && sudo systemd-tmpfiles \
                            --create /etc/tmpfiles.d/temps-xtables-lock.conf`";
    const CAPABILITY_FIX: &str = "`AmbientCapabilities=CAP_NET_ADMIN CAP_NET_RAW`";

    /// A service user, with the capabilities in `held`.
    pub(super) fn service_user(held: &str) -> ProcessUser {
        ProcessUser::parse(&format!(
            "Name:\ttemps\nUid:\t998\t998\t998\t998\nGid:\t997\t997\t997\t997\nGroups:\t985 \n\
             CapInh:\t0000000000000000\nCapEff:\t{held}\n"
        ))
        .expect("process status")
    }

    /// `CAP_NET_ADMIN` and `CAP_NET_RAW`.
    pub(super) const ALL: &str = "0000000000003000";
    /// `CAP_NET_BIND_SERVICE` and `CAP_NET_ADMIN`.
    const ADMIN: &str = "0000000000001400";
    const NONE: &str = "0000000000000000";

    #[test]
    fn a_lock_only_root_may_open_is_told_once_for_every_step() {
        let user = service_user(ALL);
        let mut told = Told::default();
        // The first step of a start meets it, on one backend.
        let (others, fix) = told.split(&user, vec![("iptables-legacy", LOCK)]);
        assert!(others.is_empty(), "the step has nothing of its own to log");
        let fix = fix.expect("told");
        assert!(fix.contains(LOCK_FIX), "{fix}");
        assert!(!fix.contains("AmbientCapabilities"), "{fix}");
        // Another lock file would not exclude Docker.
        assert!(!fix.contains("XTABLES_LOCKFILE"), "{fix}");

        // The next steps, and the same one half a minute later.
        for _ in 0..3 {
            let failed = vec![("iptables", LOCK), ("iptables-legacy", LOCK)];
            assert_eq!(told.split(&user, failed), (Vec::new(), None));
        }
    }

    /// The lock is asked for first, so a missing `CAP_NET_RAW` would only
    /// show once the lock is fixed: both are in the one message.
    #[test]
    fn the_capabilities_are_told_with_the_lock() {
        let user = service_user(ADMIN);
        let mut told = Told::default();
        let (_, fix) = told.split(&user, vec![("iptables-legacy", LOCK)]);
        let fix = fix.expect("told");
        assert!(
            fix.contains(LOCK_FIX) && fix.contains(CAPABILITY_FIX),
            "{fix}"
        );
        // The operator fixed the lock and has not restarted yet.
        let (others, fix) = told.split(&user, vec![("iptables-legacy", NOT_ROOT)]);
        assert_eq!((others, fix), (Vec::new(), None));
    }

    #[test]
    fn a_user_without_capabilities_hears_about_the_lock_only_when_it_is_in_the_way() {
        let user = service_user(NONE);
        let mut told = Told::default();
        let (others, fix) = told.split(&user, vec![("iptables-nft", NOT_ROOT)]);
        assert!(others.is_empty());
        let fix = fix.expect("told");
        assert!(
            fix.contains(CAPABILITY_FIX) && !fix.contains(XTABLES_LOCK),
            "{fix}"
        );
        // iptables-legacy was installed since: that is news.
        let failed = vec![("iptables-nft", NOT_ROOT), ("iptables-legacy", LOCK)];
        let (_, fix) = told.split(&user, failed);
        assert!(fix.expect("told").contains(LOCK_FIX));
    }

    #[test]
    fn a_step_that_is_still_refused_has_not_recovered() {
        let mut last = None;
        assert!(note_failure(&mut last, Some("busy"), true));
        assert!(!note_failure(&mut last, Some("busy"), true), "said once");
        // Only the refusal is left, which the step does not log.
        assert!(!note_failure(&mut last, None, true));
        assert_eq!(last, Some("busy"));
        // Now it works, which is news once.
        assert!(note_failure(&mut last, None, false));
        assert!(!note_failure(&mut last, None, false));
    }

    #[test]
    fn other_failures_stay_with_their_step() {
        let user = service_user(ALL);
        let mut told = Told::default();
        for reason in [
            "exit status Some(4): Another app is currently holding the xtables lock",
            // It has the capabilities, so they are not what is missing.
            NOT_ROOT,
            // Not the shared lock: the operator pointed iptables elsewhere.
            "Fatal: can't open lock file /srv/xtables.lock: Permission denied",
        ] {
            let failed = vec![("iptables", reason), ("iptables-legacy", LOCK)];
            let (others, _) = told.split(&user, failed);
            assert_eq!(others, [("iptables", reason)]);
        }
        // Root is refused for another reason, such as a security module.
        let root = ProcessUser { uid: 0, ..user };
        let (others, fix) = Told::default().split(&root, vec![("iptables-legacy", LOCK)]);
        assert_eq!((others.len(), fix), (1, None));
    }
}
