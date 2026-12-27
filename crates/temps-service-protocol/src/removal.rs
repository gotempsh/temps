// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a node agent answers to the removal of a service container.
//!
//! The answer is one text. An agent whose Docker removed the container and not
//! its data volumes says so in it, and still answers success: the container is
//! gone, and only a caller that keeps a record of the service can come back for
//! the volumes. A control plane that does not know the text reads a removal, as
//! it always did.

/// The answer to a removal that left nothing behind.
pub const REMOVED: &str = "removed with its data volumes";

/// The answer of an agent from before it told the two apart: the container is
/// gone, and a volume it could not remove is only in its own log.
const REMOVED_UNCHECKED: &str = "removed";

const REMOVED_KEEPING_VOLUMES: &str = "removed, but data volumes are left: ";

/// The answer to a removal of the container that left `volumes`, each with the
/// reason.
pub fn removed_keeping_volumes(volumes: &str) -> String {
    format!("{REMOVED_KEEPING_VOLUMES}{volumes}")
}

/// The volumes a removal answered with `answer` left behind, if any.
pub fn volumes_kept(answer: &str) -> Option<&str> {
    answer.strip_prefix(REMOVED_KEEPING_VOLUMES)
}

/// Whether `answer` leaves open that a data volume is still there. Asking the
/// same agent again settles it: it finds no container then, and answers an
/// error for a volume it cannot remove.
pub fn volumes_unchecked(answer: &str) -> bool {
    answer == REMOVED_UNCHECKED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_answer_that_names_volumes_left_some() {
        let left = "'orders_data' (volume is in use)";
        assert_eq!(volumes_kept(&removed_keeping_volumes(left)), Some(left));
        for answer in [REMOVED, "already absent", ""] {
            assert_eq!(volumes_kept(answer), None, "{answer}");
        }
    }

    #[test]
    fn only_an_older_agents_answer_leaves_the_volumes_open() {
        assert!(volumes_unchecked("removed"));
        let kept = removed_keeping_volumes("'orders_data' (volume is in use)");
        for answer in [REMOVED, "already absent", kept.as_str()] {
            assert!(!volumes_unchecked(answer), "{answer}");
        }
    }
}
