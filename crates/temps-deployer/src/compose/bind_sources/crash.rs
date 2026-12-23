// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Doing something when an update reaches a chosen step, for tests: stopping it
//! as if the process had died, or what an application could do at that moment.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::storage::Step;
use crate::compose::ComposeError;

type Action = Box<dyn FnOnce() -> Result<(), ComposeError> + Send>;

static ARMED: Mutex<Vec<(PathBuf, Step, Action)>> = Mutex::new(Vec::new());

/// Stop the next update of volumes in `binds` that reaches `step`.
pub(super) fn at(binds: &Path, step: Step) {
    arm(binds, step, move || {
        Err(ComposeError::Io(std::io::Error::other(format!(
            "injected crash after {step:?}"
        ))))
    });
}

/// Do `action` when the next update of volumes in `binds` reaches `step`.
pub(super) fn arm(
    binds: &Path,
    step: Step,
    action: impl FnOnce() -> Result<(), ComposeError> + Send + 'static,
) {
    let entry = (binds.to_path_buf(), step, Box::new(action) as Action);
    ARMED.lock().unwrap().push(entry);
}

pub(super) fn reached(binds: &Path, step: Step) -> Result<(), ComposeError> {
    let action = {
        let mut armed = ARMED.lock().unwrap();
        let index = armed
            .iter()
            .position(|(path, at, _)| path == binds && *at == step);
        index.map(|index| armed.remove(index).2)
    };
    action.map_or(Ok(()), |action| action())
}
