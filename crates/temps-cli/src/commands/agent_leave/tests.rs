// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tests for `temps agent leave` (`mod.rs`).

use super::*;

/// The retry a run with the default data directory prints.
const BARE_RETRY: &str = "sudo temps agent leave";

const NFT_LISTING: &str = "table inet filter\n\
                           table inet temps_mesh\n\
                           table ip temps_internal_proxy\n\
                           table ip nat\n\
                           table inet temps_netpol_boot_guard\n\
                           table inet temps_netpol\n\
                           table inet temps_unknown_future\n";

/// The same machine also runs the control plane: its redirect table is
/// listed beside the agent's.
const CO_LOCATED_LISTING: &str = "table ip temps_internal_proxy\n\
                                  table ip temps_internal_proxy_cp\n\
                                  table inet temps_mesh\n\
                                  table inet temps_netpol_boot_guard\n";

fn table(family: &str, name: &str) -> LeaveStep {
    LeaveStep::NftTable {
        family: family.to_string(),
        name: name.to_string(),
    }
}

#[test]
fn only_tables_known_by_name_are_taken_and_never_a_control_plane_s() {
    assert_eq!(
        agent_nft_tables(NFT_LISTING),
        vec![
            ("inet".to_string(), "temps_mesh".to_string(), true),
            ("ip".to_string(), "temps_internal_proxy".to_string(), false),
            (
                "inet".to_string(),
                "temps_netpol_boot_guard".to_string(),
                false
            ),
            ("inet".to_string(), "temps_netpol".to_string(), true),
        ]
    );
    let co_located = agent_nft_tables(CO_LOCATED_LISTING);
    assert!(
        co_located
            .iter()
            .all(|(_, name, _)| name != "temps_internal_proxy_cp"),
        "{co_located:?}"
    );
    assert!(agent_nft_tables("").is_empty());
    assert!(lists_control_plane_table(CO_LOCATED_LISTING));
    assert!(!lists_control_plane_table(NFT_LISTING));
}

/// The plan stops the agent first, removes the Docker network before
/// the bridge it is pinned to, the files after, and `agent.json` last,
/// for the overlay name the worker recorded.
#[test]
fn the_plan_follows_the_recorded_overlay_and_removes_the_config_last() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agent.json"),
        r#"{"overlay_network_name":"tnet1"}"#,
    )
    .expect("agent.json");

    let steps = leave_plan(dir.path(), Ok(Some(NFT_LISTING)), false);

    assert_eq!(steps[0], LeaveStep::AgentService);
    assert_eq!(steps[1], LeaveStep::DockerNetwork("tnet1".to_string()));
    assert_eq!(
        steps[2],
        LeaveStep::OverlayInterface {
            name: "vxlan-tnet1".to_string(),
            network: "tnet1".to_string()
        }
    );
    assert_eq!(
        steps[3],
        LeaveStep::OverlayInterface {
            name: "br-tnet1".to_string(),
            network: "tnet1".to_string()
        }
    );
    assert_eq!(steps[4], LeaveStep::Interface("temps-wg0".to_string()));
    assert!(steps.contains(&table("inet", "temps_mesh")));
    assert!(steps.contains(&table("ip", "temps_internal_proxy")));
    assert!(!steps.iter().any(|s| matches!(
        s,
        LeaveStep::NftTable { name, .. }
            if name == "filter" || name == "nat" || name == "temps_unknown_future"
    )));
    assert!(steps.contains(&LeaveStep::MeshInputRules));
    assert!(steps.contains(&LeaveStep::FirewalldZone("temps-mesh".to_string())));
    assert!(steps.contains(&LeaveStep::Path(dir.path().join("node.key.pem"))));
    assert!(steps.contains(&LeaveStep::Path(dir.path().join("wireguard"))));
    assert_eq!(
        steps[steps.len() - 2..],
        [
            LeaveStep::AgentUnit,
            LeaveStep::Path(dir.path().join("agent.json"))
        ]
    );
    assert!(!steps.iter().any(|s| matches!(s, LeaveStep::Shared(_))));
}

#[test]
fn without_a_recorded_overlay_the_default_names_are_used() {
    let dir = tempfile::tempdir().expect("tempdir");
    let steps = leave_plan(dir.path(), Ok(None), false);
    assert_eq!(steps[1], LeaveStep::DockerNetwork("temps0".to_string()));
    assert_eq!(
        steps[3],
        LeaveStep::OverlayInterface {
            name: "br-temps0".to_string(),
            network: "temps0".to_string()
        }
    );
    assert!(!steps
        .iter()
        .any(|s| matches!(s, LeaveStep::NftTable { .. })));
}

/// On a machine that also runs `temps serve`, only what is the agent's
/// alone is removed: the mesh, its keys, the lockdown table, the
/// overlay and the firewalld zone are left for the control plane, and
/// its own table is never in the plan.
#[test]
fn a_co_located_control_plane_keeps_everything_it_shares() {
    let dir = tempfile::tempdir().expect("tempdir");
    for detected_by_unit in [false, true] {
        let listing = if detected_by_unit {
            NFT_LISTING
        } else {
            CO_LOCATED_LISTING
        };
        let steps = leave_plan(dir.path(), Ok(Some(listing)), detected_by_unit);

        let shared = |step: LeaveStep| LeaveStep::Shared(Box::new(step));
        assert!(steps.contains(&shared(LeaveStep::Interface("temps-wg0".to_string()))));
        assert!(steps.contains(&shared(LeaveStep::DockerNetwork("temps0".to_string()))));
        assert!(steps.contains(&shared(table("inet", "temps_mesh"))));
        assert!(steps.contains(&shared(LeaveStep::MeshInputRules)));
        assert!(steps.contains(&shared(LeaveStep::FirewalldZone("temps-mesh".to_string()))));
        assert!(steps.contains(&shared(LeaveStep::Path(dir.path().join("wireguard")))));
        // The agent's own are still removed.
        assert!(steps.contains(&table("ip", "temps_internal_proxy")));
        assert!(steps.contains(&table("inet", "temps_netpol_boot_guard")));
        assert!(steps.contains(&LeaveStep::Path(dir.path().join("node.key.pem"))));
        assert!(
            !steps.iter().any(|s| s.to_string().contains("_cp")),
            "{steps:?}"
        );
    }
}

/// A host that records what was asked of it and really removes files.
#[derive(Default)]
struct FakeHost {
    done: Vec<String>,
    fail_interface: Option<String>,
    fail_network: bool,
    /// The overlay network is there without Temps' label.
    foreign_network: bool,
    fail_service: bool,
    service_absent: bool,
    running: Option<String>,
    /// Why the agent's lock could not be taken, if it could not.
    claim_refused: Option<String>,
    /// The standby resolver is not confirmed stopped (still
    /// `deactivating` after its stop timed out).
    standby_running: bool,
    /// Removing the agent's unit files fails.
    fail_unit: bool,
}

impl LeaveHost for FakeHost {
    fn stop_service(&mut self) -> StepOutcome {
        self.done.push("service".to_string());
        if self.fail_service {
            StepOutcome::Failed("unit is not Temps' own".to_string())
        } else if self.service_absent {
            StepOutcome::Absent
        } else {
            StepOutcome::Removed
        }
    }
    fn running_agent(&mut self) -> Option<String> {
        self.running.clone()
    }
    fn claim_agent(&mut self) -> Result<(), String> {
        self.done.push("claim".to_string());
        self.claim_refused.clone().map_or(Ok(()), Err)
    }
    fn nft_tables(&mut self) -> Result<Option<String>, String> {
        Ok(None)
    }
    fn remove(&mut self, step: &LeaveStep) -> StepOutcome {
        self.done.push(step.to_string());
        match step {
            LeaveStep::DockerNetwork(_) if self.fail_network => {
                StepOutcome::Failed("network has active endpoints".to_string())
            }
            LeaveStep::DockerNetwork(_) if self.foreign_network => StepOutcome::NotOurs,
            LeaveStep::Interface(interface)
            | LeaveStep::OverlayInterface {
                name: interface, ..
            } if self.fail_interface.as_deref() == Some(interface) => {
                StepOutcome::Failed("Operation not permitted".to_string())
            }
            LeaveStep::AgentUnit if self.fail_unit => {
                StepOutcome::Failed("systemctl daemon-reload failed".to_string())
            }
            LeaveStep::StandbyResolver if self.standby_running => StepOutcome::Failed(
                "temps-dns-standby.service did not stop (it is deactivating)".to_string(),
            ),
            LeaveStep::Path(path) => remove_path(path),
            _ => StepOutcome::Removed,
        }
    }
}

/// Every step is reported, a failure after the agent stopped does not
/// stop the rest, and the failures are counted.
#[test]
fn every_step_is_reported_and_failures_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let steps = leave_plan(dir.path(), Ok(Some(NFT_LISTING)), false);
    let mut host = FakeHost {
        fail_interface: Some("br-temps0".to_string()),
        ..FakeHost::default()
    };
    let mut out = Vec::new();

    let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

    assert_eq!(
        report,
        LeaveReport {
            failed: 1,
            not_attempted: 0
        }
    );
    let report = String::from_utf8(out).expect("utf-8");
    assert!(report.contains("Stopped and disabled the temps-agent systemd service."));
    assert!(report.contains("Removed Docker network 'temps0'."));
    assert!(
        report.contains("Could not remove network interface 'br-temps0': Operation not permitted")
    );
    assert!(report.contains("Removed network interface 'temps-wg0'."));
    assert!(report.contains("Removed nftables table inet temps_mesh."));
    assert!(report.contains("No "), "{report}");
}

/// An agent that cannot be stopped keeps everything: removing its
/// network under it would leave it running without one.
#[test]
fn an_agent_that_cannot_be_stopped_stops_the_plan() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("agent.json"), "{}").expect("agent.json");
    let steps = leave_plan(dir.path(), Ok(Some(NFT_LISTING)), false);
    let mut host = FakeHost {
        fail_service: true,
        ..FakeHost::default()
    };
    let mut out = Vec::new();

    let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

    assert_eq!(report.failed, 1);
    assert_eq!(report.not_attempted, steps.len() - 1);
    assert_eq!(host.done, vec!["service".to_string()], "nothing else ran");
    assert!(dir.path().join("agent.json").exists());
    let report = String::from_utf8(out).expect("utf-8");
    assert!(report.contains("unit is not Temps' own"), "{report}");
    assert!(report.contains("nothing else was removed"), "{report}");
    assert!(
        report.contains("  - network interface 'temps-wg0'"),
        "{report}"
    );
}

/// An agent still running after its service step, whether the unit's
/// stop failed unnoticed or it was started by hand with no unit, keeps
/// everything, as one that cannot be stopped does.
#[test]
fn an_agent_still_running_after_its_service_step_stops_the_plan() {
    for service_absent in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("agent.json"), "{}").expect("agent.json");
        let steps = leave_plan(dir.path(), Ok(Some(NFT_LISTING)), false);
        let mut host = FakeHost {
            service_absent,
            running: Some("process 812: /usr/local/bin/temps agent".to_string()),
            ..FakeHost::default()
        };
        let mut out = Vec::new();

        let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

        assert_eq!(report.failed, 1);
        assert_eq!(report.not_attempted, steps.len() - 1);
        assert_eq!(host.done, vec!["service".to_string()], "nothing else ran");
        assert!(dir.path().join("agent.json").exists());
        let printed = String::from_utf8(out).expect("utf-8");
        assert!(
            printed.contains("the agent may still be running (process 812"),
            "{printed}"
        );
    }
}

/// A filesystem a test describes: symbolic links (target, owner), the
/// directories someone other than root can change, and what is missing.
/// Everything else is a directory root controls. It counts the `lstat`s
/// it answers.
#[derive(Default)]
struct FakePaths {
    links: std::collections::HashMap<PathBuf, (PathBuf, u32)>,
    user_writable: Vec<PathBuf>,
    missing: std::cell::RefCell<Vec<PathBuf>>,
    lstats: std::cell::Cell<usize>,
    created: std::cell::RefCell<Vec<PathBuf>>,
}

impl FakePaths {
    fn link(mut self, link: &str, target: &str, owner: u32) -> Self {
        self.links
            .insert(PathBuf::from(link), (PathBuf::from(target), owner));
        self
    }
    fn user_writable(mut self, dir: &str) -> Self {
        self.user_writable.push(PathBuf::from(dir));
        self
    }
    fn missing(self, path: &str) -> Self {
        self.missing.borrow_mut().push(PathBuf::from(path));
        self
    }
    /// `path` with every link on it followed and `..` applied.
    fn resolve(&self, path: &Path, hops: usize) -> std::io::Result<PathBuf> {
        if hops > MAX_LINKS {
            return Err(std::io::Error::other("link loop"));
        }
        let mut resolved = PathBuf::from("/");
        for component in path.components() {
            match component {
                std::path::Component::Normal(name) => {
                    resolved.push(name);
                    if let Some((target, _)) = self.links.get(&resolved) {
                        let parent = resolved.parent().unwrap_or(Path::new("/"));
                        resolved = self.resolve(&parent.join(target), hops + 1)?;
                    }
                }
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                _ => {}
            }
        }
        Ok(resolved)
    }
}

impl PathFacts for FakePaths {
    fn entry(&self, path: &Path) -> std::io::Result<PathEntry> {
        self.lstats.set(self.lstats.get() + 1);
        if self.missing.borrow().iter().any(|missing| missing == path) {
            return Ok(PathEntry::Missing);
        }
        if let Some((target, owner)) = self.links.get(path) {
            // As the kernel does: a trailing separator follows the link.
            if path.as_os_str().to_string_lossy().ends_with('/') {
                return self.entry(&self.resolve(path, 0)?);
            }
            return Ok(PathEntry::Link {
                target: target.clone(),
                owner: *owner,
            });
        }
        Ok(PathEntry::Directory {
            untrusted: self
                .user_writable
                .iter()
                .any(|dir| dir == path)
                .then(|| format!("{} is writable by uid 1000", path.display())),
        })
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        self.resolve(path, 0)
    }
    fn not_root_controlled(&self, dir: &Path) -> anyhow::Result<Option<String>> {
        Ok(dir
            .ancestors()
            .find(|ancestor| self.user_writable.iter().any(|w| w == ancestor))
            .map(|ancestor| format!("{} is writable by uid 1000", ancestor.display())))
    }
    fn create_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.missing
            .borrow_mut()
            .retain(|missing| !dir.starts_with(missing));
        self.created.borrow_mut().push(dir.to_path_buf());
        Ok(())
    }
}

fn refused(path: &str, paths: &FakePaths) -> String {
    trusted_data_dir(Path::new(path), paths)
        .expect("checked")
        .expect_err("refused")
}

/// A data directory moved onto a bigger volume through a root-owned
/// link, to a root-owned target, is accepted, and `leave` works on the
/// real directory.
#[test]
fn a_root_owned_link_to_a_root_owned_target_is_accepted() {
    let paths = FakePaths::default().link("/var/lib/temps", "/mnt/data/temps", 0);
    assert_eq!(
        trusted_data_dir(Path::new("/var/lib/temps"), &paths).expect("checked"),
        Ok(DataDir::Real(PathBuf::from("/mnt/data/temps")))
    );
    // A chain of root's links, one relative, and a trailing separator.
    let chained = FakePaths::default()
        .link("/var/lib/temps", "/mnt/data/temps", 0)
        .link("/mnt/data", "volumes/big", 0);
    assert_eq!(
        trusted_data_dir(Path::new("/var/lib/temps/"), &chained).expect("checked"),
        Ok(DataDir::Real(PathBuf::from("/mnt/volumes/big/temps")))
    );
}

/// A link whose target sits under a directory another user can change,
/// a link that is not root's, a link in such a directory, such a link
/// further down the chain, a user-controlled directory a link's target
/// only passes through, or a `..`: each is refused, naming why.
#[test]
fn a_link_to_a_target_under_a_user_writable_directory_is_refused() {
    let under_user_dir = FakePaths::default()
        .link("/var/lib/temps", "/mnt/data/temps", 0)
        .user_writable("/mnt/data");
    assert!(
        refused("/var/lib/temps", &under_user_dir).contains("/mnt/data is writable by uid 1000")
    );

    let user_link = FakePaths::default().link("/var/lib/temps", "/mnt/data/temps", 1000);
    assert!(refused("/var/lib/temps", &user_link)
        .contains("/var/lib/temps is a symbolic link owned by uid 1000"));

    let in_user_dir = FakePaths::default()
        .link("/home/ops/temps", "/mnt/data/temps", 0)
        .user_writable("/home/ops");
    assert!(refused("/home/ops/temps", &in_user_dir).contains("/home/ops is writable"));

    let down_the_chain = FakePaths::default()
        .link("/var/lib/temps", "/mnt/data/temps", 0)
        .link("/mnt/data", "/home/ops/data", 1000);
    assert!(refused("/var/lib/temps", &down_the_chain)
        .contains("/mnt/data is a symbolic link owned by uid 1000"));

    // Passing through a user's directory, even one `..` leaves again.
    let through = FakePaths::default()
        .link("/var/lib/temps", "/srv/ops/hop/../../safe/temps", 0)
        .user_writable("/srv/ops");
    assert!(refused("/var/lib/temps", &through).contains("/srv/ops is writable"));
    let parent = FakePaths::default().link("/var/lib/temps", "/srv/hop/../safe/temps", 0);
    assert!(refused("/var/lib/temps", &parent).contains("`..`"));
    assert!(refused("/var/lib/../lib/temps", &FakePaths::default()).contains("`..`"));
}

/// A trailing separator never hides a user's link: the path is walked
/// by component, so the link itself is checked, not what it leads to.
#[test]
fn a_trailing_separator_does_not_hide_a_users_link() {
    let paths = FakePaths::default().link("/home/ops/data", "/srv/temps", 1000);
    for path in ["/home/ops/data/", "/home/ops/data/.", "/home/ops/./data"] {
        assert!(
            refused(path, &paths).contains("/home/ops/data is a symbolic link owned by uid 1000"),
            "{path}"
        );
    }
}

/// A data directory that does not exist, behind a trusted link or a
/// dangling one, has nothing to remove: it is created empty under its
/// checked parent, checked again, and holds the join lock, so no join
/// starts meanwhile. A `..` that would lead elsewhere once it exists is
/// refused before anything is created.
#[test]
fn a_missing_data_directory_has_nothing_to_remove() {
    let alias = FakePaths::default()
        .link("/root/alias", "/root/safe", 0)
        .missing("/root/safe/missing");
    assert_eq!(
        trusted_data_dir(Path::new("/root/alias/missing/temps"), &alias).expect("checked"),
        Ok(DataDir::Missing {
            missing: PathBuf::from("/root/safe/missing"),
            real: PathBuf::from("/root/safe/missing/temps"),
        })
    );
    assert_eq!(
        prepare_data_dir(Path::new("/root/alias/missing/temps"), &alias).expect("checked"),
        Ok(Prepared {
            real: PathBuf::from("/root/safe/missing/temps"),
            missing: Some(PathBuf::from("/root/safe/missing")),
        })
    );
    assert_eq!(
        *alias.created.borrow(),
        vec![PathBuf::from("/root/safe/missing/temps")]
    );

    let dangling = FakePaths::default()
        .link("/root/temps-link", "/root/temps-data", 0)
        .missing("/root/temps-data");
    assert_eq!(
        prepare_data_dir(Path::new("/root/temps-link"), &dangling).expect("checked"),
        Ok(Prepared {
            real: PathBuf::from("/root/temps-data"),
            missing: Some(PathBuf::from("/root/temps-data")),
        })
    );

    // The escape through a missing directory: refused, nothing created.
    let escape = FakePaths::default()
        .link("/root/alias", "/root/safe", 0)
        .missing("/root/safe/missing");
    assert!(prepare_data_dir(
        Path::new("/root/alias/missing/../../../home/ops/data"),
        &escape
    )
    .expect("checked")
    .is_err());
    let through_link = FakePaths::default()
        .link("/root/alias", "/root/safe/gone/../../home/ops/data", 0)
        .missing("/root/safe/gone");
    assert!(prepare_data_dir(Path::new("/root/alias"), &through_link)
        .expect("checked")
        .expect_err("refused")
        .contains("`..`"));
    assert!(escape.created.borrow().is_empty());
    assert!(through_link.created.borrow().is_empty());

    // And the plan then keeps nothing in the data directory.
    let dir = tempfile::tempdir().expect("tempdir");
    let steps = without_data_dir(leave_plan(dir.path(), Ok(Some(NFT_LISTING)), false));
    assert!(!steps.iter().any(|step| matches!(step, LeaveStep::Path(_))));
    assert!(steps.contains(&LeaveStep::AgentService));
    assert!(steps.contains(&LeaveStep::AgentUnit));
}

/// Past 40 links in all the path is refused, as the kernel would.
#[test]
fn more_than_forty_links_are_refused() {
    let chain = |links: usize| {
        let mut paths = FakePaths::default();
        for hop in 0..links {
            let target = if hop + 1 == links {
                "/data".to_string()
            } else {
                format!("/l{}", hop + 1)
            };
            paths = paths.link(&format!("/l{hop}"), &target, 0);
        }
        paths
    };
    assert_eq!(
        trusted_data_dir(Path::new("/l0"), &chain(MAX_LINKS)).expect("checked"),
        Ok(DataDir::Real(PathBuf::from("/data")))
    );
    assert!(refused("/l0", &chain(MAX_LINKS + 1)).contains("more than 40 symbolic links"));
}

/// Links nested in each other's targets are each checked once: the walk
/// takes a few `lstat`s per link, not twice as many for each one more.
#[test]
fn nested_links_are_walked_in_linear_steps() {
    let depth = 30;
    let mut paths = FakePaths::default().link("/l0", "/d0", 0);
    let mut path = String::from("/l0");
    for hop in 1..depth {
        paths = paths.link(&format!("/d{}/l{hop}", hop - 1), &format!("/d{hop}"), 0);
        path.push_str(&format!("/l{hop}"));
    }
    assert_eq!(
        trusted_data_dir(Path::new(&path), &paths).expect("checked"),
        Ok(DataDir::Real(PathBuf::from(format!("/d{}", depth - 1))))
    );
    assert!(
        paths.lstats.get() <= 4 * depth + 4,
        "{} lstats for {depth} links",
        paths.lstats.get()
    );
}

/// On this machine: this test's own directory (not root's unless the
/// test runs as root) and a link in it are refused; a root-owned
/// directory is accepted, and one missing under it has nothing to clean.
#[cfg(unix)]
#[test]
fn a_data_directory_root_does_not_control_is_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let real = std::fs::canonicalize(dir.path()).expect("canonical");
    let link = real.join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        // Refused at the first directory on the way that is not
        // root's alone: the world-writable `/tmp`, or the test's own.
        assert!(trusted_data_dir(&real, &SystemPaths)
            .expect("checked")
            .is_err());
        assert!(trusted_data_dir(&link, &SystemPaths)
            .expect("checked")
            .is_err());
    }
    let usr = std::fs::canonicalize("/usr").expect("usr");
    assert_eq!(
        trusted_data_dir(&usr, &SystemPaths).expect("checked"),
        Ok(DataDir::Real(usr.clone()))
    );
    assert_eq!(
        trusted_data_dir(&usr.join("temps-leave-test-missing"), &SystemPaths).expect("checked"),
        Ok(DataDir::Missing {
            missing: usr.join("temps-leave-test-missing"),
            real: usr.join("temps-leave-test-missing"),
        })
    );
}

/// A link at a data path is removed as a link: what it points to, and
/// what is in it, stay.
#[cfg(unix)]
#[test]
fn a_link_at_a_data_path_is_removed_without_following_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).expect("dir");
    std::fs::write(elsewhere.join("keep"), "keep me").expect("file");
    let link = dir.path().join("wireguard");
    std::os::unix::fs::symlink(&elsewhere, &link).expect("symlink");

    assert_eq!(remove_path(&link), StepOutcome::Removed);
    assert!(std::fs::symlink_metadata(&link).is_err());
    assert_eq!(
        std::fs::read_to_string(elsewhere.join("keep")).expect("kept"),
        "keep me"
    );
}

/// A mesh interface that could not be removed keeps the lockdown table
/// that keeps mesh peers off this host's other ports.
#[test]
fn a_mesh_interface_that_stays_keeps_its_lockdown_and_firewall_rules() {
    let dir = tempfile::tempdir().expect("tempdir");
    let steps = leave_plan(dir.path(), Ok(Some(NFT_LISTING)), false);
    let mut host = FakeHost {
        fail_interface: Some("temps-wg0".to_string()),
        ..FakeHost::default()
    };
    let mut out = Vec::new();

    run_plan(&mut host, &steps, BARE_RETRY, &mut out);

    assert!(!host.done.iter().any(|d| d.contains("temps_mesh")));
    let printed = String::from_utf8(out).expect("utf-8");
    assert!(
        printed.contains("Left nftables table inet temps_mesh: it keeps mesh peers"),
        "{printed}"
    );
    for step in [
        "the WireGuard mesh's iptables rules",
        "firewalld zone 'temps-mesh'",
    ] {
        assert!(!host.done.iter().any(|d| d.contains(step)), "{step}");
        assert!(
            printed.contains(&format!("Left {step}: temps-wg0 is still there")),
            "{printed}"
        );
    }
}

/// Unit files that could not be removed keep `agent.json`: a retry
/// still finds this worker's overlay name in it.
#[test]
fn a_unit_that_could_not_be_removed_keeps_the_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agent.json"),
        r#"{"overlay_network_name":"tnet1"}"#,
    )
    .expect("config");
    let steps = leave_plan(dir.path(), Ok(None), false);
    let mut host = FakeHost {
        fail_unit: true,
        ..FakeHost::default()
    };

    let report = run_plan(&mut host, &steps, BARE_RETRY, &mut Vec::new());

    assert_eq!(report.failed, 1);
    assert!(dir.path().join("agent.json").exists());
}

/// A standby resolver not confirmed stopped keeps its files: its
/// socket, lock and saved zone in `dns/` are never removed under it, and
/// nothing after it is tried.
#[test]
fn a_resolver_not_confirmed_stopped_keeps_its_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join("dns")).expect("dns");
    std::fs::write(dir.path().join("dns").join("zone.json"), "{}").expect("zone");
    std::fs::write(dir.path().join("agent.json"), "{}").expect("config");
    let steps = leave_plan(dir.path(), Ok(None), false);
    let standby = steps
        .iter()
        .position(|step| *step == LeaveStep::StandbyResolver)
        .expect("a standby step");
    let mut host = FakeHost {
        standby_running: true,
        ..FakeHost::default()
    };
    let mut out = Vec::new();

    let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

    assert_eq!(report.failed, 1);
    assert_eq!(report.not_attempted, steps.len() - standby - 1);
    assert!(dir.path().join("dns").join("zone.json").exists());
    assert!(dir.path().join("agent.json").exists());
    let printed = String::from_utf8(out).expect("utf-8");
    assert!(printed.contains("it is deactivating"), "{printed}");
    assert!(printed.contains("nothing else was removed"), "{printed}");
}

/// No agent may start from the config `leave` is removing: one that
/// takes the agent's lock first stops the plan, like a running one.
#[test]
fn an_agent_lock_taken_meanwhile_stops_the_plan() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("node.key.pem"), "key").expect("key");
    let steps = leave_plan(dir.path(), Ok(None), false);
    let mut host = FakeHost {
        claim_refused: Some("a process took agent.lock meanwhile".to_string()),
        ..FakeHost::default()
    };
    let mut out = Vec::new();

    let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

    assert_eq!(report.not_attempted, steps.len() - 1);
    assert_eq!(host.done, vec!["service", "claim"]);
    assert!(dir.path().join("node.key.pem").exists());
    let printed = String::from_utf8(out).expect("utf-8");
    assert!(
        printed.contains("a process took agent.lock meanwhile"),
        "{printed}"
    );
}

/// The standby resolver is stopped only once no agent runs, after the
/// agent's service, and before the state it answers from goes.
#[test]
fn the_standby_resolver_stops_after_the_agent_and_before_its_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let steps = leave_plan(dir.path(), Ok(None), false);
    let standby = steps
        .iter()
        .position(|step| *step == LeaveStep::StandbyResolver)
        .expect("a standby step");
    let dns = steps
        .iter()
        .position(|step| matches!(step, LeaveStep::Path(path) if path.ends_with("dns")))
        .expect("a dns step");
    assert!(standby > 0 && standby < dns);

    // An agent still running: the standby is never touched.
    let mut host = FakeHost {
        running: Some("process 42 (temps)".to_string()),
        ..FakeHost::default()
    };
    run_plan(&mut host, &steps, BARE_RETRY, &mut Vec::new());
    assert!(!host.done.iter().any(|d| d.contains("temps-dns-standby")));
}

/// Only a missing `agent.json`, or one naming no overlay, means the
/// default overlay. One that cannot be read or parsed, or names an
/// invalid overlay, stops `leave` before it changes anything.
#[test]
fn an_unreadable_config_is_never_taken_for_the_default_overlay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = dir.path().join("agent.json");
    assert_eq!(recorded_overlay(dir.path()), Ok(None));

    std::fs::write(&config, r#"{"node_name":"w1"}"#).expect("write");
    assert_eq!(recorded_overlay(dir.path()), Ok(None));

    std::fs::write(&config, r#"{"overlay_network_name":"tnet1"}"#).expect("write");
    assert_eq!(
        recorded_overlay(dir.path())
            .expect("valid")
            .map(|o| o.docker_network),
        Some("tnet1".to_string())
    );

    for broken in [
        "{not json",
        r#"{"overlay_network_name":"bad name!"}"#,
        r#"{"overlay_network_name":7}"#,
    ] {
        std::fs::write(&config, broken).expect("write");
        let refused = recorded_overlay(dir.path()).expect_err(broken);
        assert!(refused.contains("agent.json"), "{refused}");
    }

    // Not readable as a file at all.
    std::fs::remove_file(&config).expect("remove");
    std::fs::create_dir(&config).expect("dir");
    assert!(recorded_overlay(dir.path()).is_err());
}

/// Only a missing executable is "not installed": a probe that timed
/// out or failed is an error the step reports.
#[cfg(unix)]
#[test]
fn a_probe_that_did_not_answer_is_not_a_missing_tool() {
    use std::os::unix::process::ExitStatusExt;
    let output = |code: i32| std::process::Output {
        status: std::process::ExitStatus::from_raw(code << 8),
        stdout: Vec::new(),
        stderr: b"broken".to_vec(),
    };
    assert_eq!(probe_outcome("nft", Ok(Some(output(0)))), Ok(true));
    assert!(probe_outcome("nft", Ok(Some(output(1))))
        .expect_err("failed")
        .contains("broken"));
    assert!(probe_outcome("nft", Ok(None))
        .expect_err("timed out")
        .contains("did not finish"));
    assert_eq!(
        probe_outcome(
            "nft",
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        ),
        Ok(false)
    );
    assert!(probe_outcome(
        "nft",
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    )
    .is_err());
    assert_eq!(installed("temps-no-such-tool-for-leave-tests"), Ok(false));
}

/// Docker is asked on the local engine whatever the operator's
/// environment points at: another daemon's "no such network" must not
/// make the local overlay's interfaces look free.
#[test]
fn docker_is_asked_on_the_local_engine() {
    let command = local_docker(&["network", "inspect", "temps0"]);
    let envs: Vec<_> = command.get_envs().collect();
    assert!(envs.contains(&(
        std::ffi::OsStr::new("DOCKER_HOST"),
        Some(std::ffi::OsStr::new(LOCAL_DOCKER_HOST))
    )));
    assert!(envs.contains(&(std::ffi::OsStr::new("DOCKER_CONTEXT"), None)));
}

/// The overlay's VXLAN device and bridge stay while its Docker network
/// could not be removed: containers still attached to it keep their
/// network, and so does the mesh interface its VXLAN device runs over.
/// The rest is still removed.
#[test]
fn an_overlay_network_that_stays_keeps_its_interfaces() {
    // It could not be removed (containers attached), or it is not
    // Temps' (a same-named network labelled otherwise): either way it
    // stays, and so do the interfaces it is pinned to.
    for (failing, foreign) in [(true, false), (false, true)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let steps = leave_plan(dir.path(), Ok(Some(NFT_LISTING)), false);
        let mut host = FakeHost {
            fail_network: failing,
            foreign_network: foreign,
            ..FakeHost::default()
        };
        let mut out = Vec::new();

        let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

        assert_eq!(report.failed, usize::from(failing));
        assert!(!host.done.iter().any(|d| d.contains("vxlan-temps0")));
        assert!(!host.done.iter().any(|d| d.contains("br-temps0")));
        assert!(!host.done.iter().any(|d| d.contains("temps-wg0")));
        // The mesh lockdown stays with the mesh: without it, mesh peers
        // reach this host's other ports (SSH).
        assert!(!host.done.iter().any(|d| d.contains("temps_mesh")));
        // And so do the rules that let the overlay's VXLAN traffic in.
        assert!(!host.done.iter().any(|d| d.contains("iptables rules")));
        assert!(!host.done.iter().any(|d| d.contains("temps-mesh")));
        assert!(host.done.iter().any(|d| d.contains("temps_internal_proxy")));
        assert!(host.done.iter().any(|d| d.contains("temps-dns-standby")));
        let printed = String::from_utf8(out).expect("utf-8");
        assert!(
            printed.contains(
                "Left network interface 'temps-wg0': Docker network 'temps0' is still there \
                 and its VXLAN device runs over it"
            ),
            "{printed}"
        );
        assert!(
            printed.contains(
                "Left network interface 'br-temps0': Docker network 'temps0' is still there"
            ),
            "{printed}"
        );
    }
}

#[test]
fn only_the_running_agent_is_taken_for_the_agent() {
    let args = |line: &str| line.split(' ').map(str::to_string).collect::<Vec<_>>();
    let agent = |line: &str| is_agent_command(&args(line), false);
    assert!(agent("/usr/local/bin/temps agent"));
    assert!(agent("temps agent --data-dir /var/lib/temps"));
    assert!(agent("/opt/temps-1.4 --log-level debug agent"));
    assert!(!agent("/usr/local/bin/temps agent leave"));
    assert!(!agent("temps agent labels set zone=a"));
    assert!(!agent("temps agent dns-standby"));
    assert!(!agent("temps serve"));
    assert!(!agent("/usr/bin/vim agent"));
    assert!(!agent("temps"));
    assert!(!is_agent_command(&[], false));
    // The Temps binary renamed: it is the binary running `leave`.
    assert!(is_agent_command(&args("/opt/worker-runtime agent"), true));
    assert!(!is_agent_command(
        &args("/opt/worker-runtime agent labels"),
        true
    ));

    let serve = |line: &str, same| is_serve_command(&args(line), same);
    assert!(serve("/usr/local/bin/temps serve --port 8080", false));
    assert!(serve("/opt/cp-runtime serve", true));
    assert!(!serve("/usr/local/bin/temps agent", false));
    assert!(!serve("/usr/bin/python3 -m http.server serve", false));
}

/// The message naming a running agent never repeats its arguments: a
/// foreground agent may have been given its token on the command line.
#[test]
fn a_running_agent_is_named_without_its_arguments() {
    let args: Vec<String> = "/usr/local/bin/temps agent --token tk_secret_value \
                             --control-plane-url https://cp.example"
        .split_whitespace()
        .map(str::to_string)
        .collect();

    let described = describe_process("4242", &args);

    assert_eq!(described, "process 4242 (temps)");
    assert!(!described.contains("tk_secret_value"));
    assert!(!described.contains("--token"));
    assert_eq!(describe_process("7", &[]), "process 7 (unknown executable)");
}

/// The installed agent unit's data directory is the one cleaned; an
/// explicit --data-dir that disagrees stops before anything changes.
#[test]
fn the_installed_units_data_directory_is_the_one_left() {
    let default = || PathBuf::from("/root/.temps");
    let unit = || Some(PathBuf::from("/var/lib/temps"));

    assert_eq!(
        leave_data_dir(None, unit(), default),
        Ok(PathBuf::from("/var/lib/temps"))
    );
    assert_eq!(
        leave_data_dir(Some(Path::new("/var/lib/temps/")), unit(), default),
        Ok(PathBuf::from("/var/lib/temps/"))
    );
    assert_eq!(
        leave_data_dir(None, None, default),
        Ok(PathBuf::from("/root/.temps"))
    );
    assert_eq!(
        leave_data_dir(Some(Path::new("/srv/other")), None, default),
        Ok(PathBuf::from("/srv/other"))
    );
    let mismatch = leave_data_dir(Some(Path::new("/root/.temps")), unit(), default)
        .expect_err("a mismatch stops");
    assert!(mismatch.contains("/root/.temps"), "{mismatch}");
    assert!(mismatch.contains("/var/lib/temps"), "{mismatch}");
    assert!(mismatch.contains("nothing was changed"), "{mismatch}");
}

/// Only Docker's own "no such network" answer makes the overlay
/// network absent. A daemon that is down or does not answer leaves it
/// unknown, which fails the step, so its interfaces and `agent.json`
/// stay.
#[test]
fn only_docker_confirming_the_network_is_gone_makes_it_absent() {
    let failed = |reason: &str| network_lookup(Err(reason.to_string()));
    assert_eq!(
        failed("Error response from daemon: network temps0 not found"),
        NetworkLookup::Absent
    );
    assert_eq!(
        failed("Error: No such network: temps0"),
        NetworkLookup::Absent
    );
    for unreachable in [
        "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker \
         daemon running?",
        "`docker network inspect -f x temps0` did not finish within 30s and was stopped",
        "permission denied while trying to connect to the Docker daemon socket",
    ] {
        assert!(
            matches!(failed(unreachable), NetworkLookup::Unknown(_)),
            "{unreachable}"
        );
    }
    let labels = |json: &str| network_lookup(Ok(format!("{json}\n")));
    assert_eq!(labels("null"), NetworkLookup::NotOurs);
    assert_eq!(labels(r#"{"other":"x"}"#), NetworkLookup::NotOurs);
    assert_eq!(
        labels(r#"{"sh.temps.network":"multi-node-overlay"}"#),
        NetworkLookup::Ours
    );
    // Any other value of the label is not the overlay Temps created,
    // trailing whitespace included: the value is compared as stored.
    assert_eq!(
        labels(r#"{"sh.temps.network":"true"}"#),
        NetworkLookup::NotOurs
    );
    assert_eq!(
        labels(r#"{"sh.temps.network":"multi-node-overlay "}"#),
        NetworkLookup::NotOurs
    );
    assert!(matches!(labels("<no value>"), NetworkLookup::Unknown(_)));
    assert!(interface_missing("Device \"br-temps0\" does not exist."));
    assert!(!interface_missing(
        "RTNETLINK answers: Operation not permitted"
    ));
}

/// A host command still running at its deadline is killed, and the
/// error names it.
#[cfg(unix)]
#[test]
fn a_command_past_its_deadline_is_stopped_and_named() {
    let started = std::time::Instant::now();
    let error = run("sleep", &["30"], Duration::from_secs(1)).expect_err("stopped");
    assert!(started.elapsed() < Duration::from_secs(10), "it was killed");
    assert_eq!(error, "`sleep 30` did not finish within 1s and was stopped");
    assert_eq!(run("true", &[], Duration::from_secs(10)), Ok(String::new()));
}

/// A run that fails partway keeps `agent.json`, so the next run still
/// removes the worker's own overlay network rather than the default.
#[test]
fn a_retry_after_a_failure_still_knows_the_custom_overlay() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("agent.json"),
        r#"{"overlay_network_name":"tnet1"}"#,
    )
    .expect("agent.json");
    std::fs::write(dir.path().join("node.key.pem"), "key").expect("key");

    let steps = leave_plan(dir.path(), Ok(None), false);
    let mut host = FakeHost {
        fail_network: true,
        ..FakeHost::default()
    };
    let mut out = Vec::new();
    let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

    assert_eq!(report.failed, 1);
    assert!(dir.path().join("agent.json").exists(), "kept for the retry");
    assert!(!dir.path().join("node.key.pem").exists());
    let printed = String::from_utf8(out).expect("utf-8");
    assert!(
        printed.contains("Could not remove Docker network 'tnet1'"),
        "{printed}"
    );
    assert!(printed.contains("agent.json: something above"), "{printed}");

    let retry = leave_plan(dir.path(), Ok(None), false);
    assert_eq!(retry[1], LeaveStep::DockerNetwork("tnet1".to_string()));
    let mut host = FakeHost::default();
    let report = run_plan(&mut host, &retry, BARE_RETRY, &mut Vec::new());
    assert_eq!(report, LeaveReport::default());
    assert!(
        !dir.path().join("agent.json").exists(),
        "removed once all else is"
    );
}

/// A worker installed with `--data-dir`: `leave` read that directory
/// from its unit. When a later step fails, every retry it prints names
/// the directory (a bare one would look in the default and miss the
/// kept `agent.json`), and the unit, which records it, is kept too.
#[test]
fn a_failed_run_for_a_custom_data_dir_prints_a_retry_that_finds_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("var lib temps");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    std::fs::write(
        data_dir.join("agent.json"),
        r#"{"overlay_network_name":"tnet1"}"#,
    )
    .expect("agent.json");
    let default = dir.path().join("root").join(".temps");

    let retry = retry_command(&data_dir, &default);
    assert_eq!(
        retry,
        format!("sudo temps agent leave --data-dir '{}'", data_dir.display())
    );
    assert_eq!(retry_command(&default, &default), BARE_RETRY);

    let steps = leave_plan(&data_dir, Ok(None), false);
    let mut host = FakeHost {
        fail_interface: Some("temps-wg0".to_string()),
        ..FakeHost::default()
    };
    let mut out = Vec::new();
    let report = run_plan(&mut host, &steps, &retry, &mut out);

    assert_eq!(report.failed, 1);
    let printed = String::from_utf8(out).expect("utf-8");
    assert!(
        printed.contains(&format!("for the next `{retry}`")),
        "{printed}"
    );
    assert!(
        printed.contains("Left the temps-agent systemd unit files"),
        "{printed}"
    );
    assert!(
        !host.done.iter().any(|d| d.contains("unit files")),
        "the unit is kept: {:?}",
        host.done
    );
    assert!(data_dir.join("agent.json").exists());

    // Once everything else is gone, the unit goes, then `agent.json`.
    let mut host = FakeHost::default();
    let report = run_plan(&mut host, &steps, &retry, &mut Vec::new());
    assert_eq!(report, LeaveReport::default());
    let last_two = &host.done[host.done.len() - 2..];
    assert_eq!(last_two[0], "the temps-agent systemd unit files");
    assert!(last_two[1].ends_with("agent.json"), "{last_two:?}");
}

/// A table listed in the plan but gone by its step (stopping the agent
/// removes its redirect table) is reported absent, so a clean leave
/// does not fail on it; any other nft error is still a failure.
#[test]
fn a_table_gone_before_its_step_does_not_fail_the_leave() {
    assert_eq!(
        nft_delete_outcome(Err(
            "Error: Could not process rule: No such file or directory\n\
                                delete table ip temps_internal_proxy"
                .to_string()
        )),
        StepOutcome::Absent
    );
    assert_eq!(nft_delete_outcome(Ok(String::new())), StepOutcome::Removed);
    assert!(matches!(
        nft_delete_outcome(Err(
            "Error: Could not process rule: Operation not permitted".to_string()
        )),
        StepOutcome::Failed(_)
    ));
    assert!(matches!(
        nft_delete_outcome(Err(
            "`nft delete table ip temps_mesh` did not finish within 30s and was stopped"
                .to_string()
        )),
        StepOutcome::Failed(_)
    ));
}

/// `nft list tables` failing on a host with nftables is not "no tables":
/// the step fails with the reason, and `agent.json` is kept for a retry.
#[test]
fn a_failed_nft_listing_fails_the_run_and_keeps_the_config() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("agent.json"), "{}").expect("agent.json");
    let steps = leave_plan(
        dir.path(),
        Err("`nft list tables` did not finish within 30s and was stopped"),
        false,
    );
    assert!(steps.contains(&LeaveStep::UnlistedNftTables(
        "`nft list tables` did not finish within 30s and was stopped".to_string()
    )));

    let mut host = FakeHost::default();
    let mut out = Vec::new();
    let report = run_plan(&mut host, &steps, BARE_RETRY, &mut out);

    assert_eq!(report.failed, 1);
    assert!(dir.path().join("agent.json").exists());
    let printed = String::from_utf8(out).expect("utf-8");
    assert!(
        printed.contains("Could not remove the agent's nftables tables: `nft list tables` failed"),
        "{printed}"
    );
    // Without nftables at all there is nothing to fail.
    assert!(!leave_plan(dir.path(), Ok(None), false)
        .iter()
        .any(|step| matches!(step, LeaveStep::UnlistedNftTables(_))));
}

#[test]
fn a_path_that_is_gone_is_reported_absent_and_a_directory_is_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert_eq!(
        remove_path(&dir.path().join("nothing")),
        StepOutcome::Absent
    );
    let keys = dir.path().join("wireguard");
    std::fs::create_dir(&keys).expect("dir");
    std::fs::write(keys.join("private.key"), "secret").expect("key");
    assert_eq!(remove_path(&keys), StepOutcome::Removed);
    assert!(!keys.exists());
}

/// A `temps join` that creates the data directory and writes to it after
/// `leave` found it missing, but before `leave` took the join lock, is not
/// taken for a missing directory: what it wrote is cleaned up like any
/// present data directory. With nothing written, the directory still counts
/// as missing.
#[test]
fn a_join_writing_before_the_lock_is_not_taken_for_a_missing_directory() {
    // One directory per case: nothing here reacquires a lock it let go,
    // which a child process another test spawns could briefly still hold
    // (it shares open files from fork until exec).
    let created = |dir: &tempfile::TempDir| {
        let created = dir.path().join("temps");
        std::fs::create_dir(&created).expect("dir");
        Prepared {
            real: created.clone(),
            missing: Some(created),
        }
    };

    let quiet_dir = tempfile::tempdir().expect("tempdir");
    let quiet = lock_data_dir(created(&quiet_dir), BARE_RETRY, |_| {}).expect("locked");
    assert_eq!(quiet.missing.as_deref(), Some(quiet.real.as_path()));

    let joined_dir = tempfile::tempdir().expect("tempdir");
    let prepared = created(&joined_dir);
    let real = prepared.real.clone();
    let joined = lock_data_dir(prepared, BARE_RETRY, |dir| {
        std::fs::write(dir.join("agent.json"), r#"{"node_name":"w1"}"#).expect("join wrote");
    })
    .expect("locked");
    assert_eq!(joined.missing, None);
    assert_eq!(joined.real, real);
}
