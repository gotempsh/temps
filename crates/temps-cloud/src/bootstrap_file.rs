// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Reading the `cloud-oidc.json` bootstrap file, which a starting server does
//! twice: for the app domain, then for everything else.

use std::path::Path;

use tokio::io::AsyncReadExt;

/// The largest file read: a wrong one must not fill the memory.
const MAX_BYTES: u64 = 64 * 1024;

pub(crate) async fn read_bootstrap_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("it is larger than {MAX_BYTES} bytes"),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_file_over_the_limit_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cloud-oidc.json");
        for (size, read) in [(MAX_BYTES, true), (MAX_BYTES + 1, false)] {
            std::fs::write(&path, vec![b' '; size as usize]).expect("fixture");
            match read_bootstrap_file(&path).await {
                Ok(bytes) => assert!(read && bytes.len() as u64 == size, "{size}"),
                Err(error) => {
                    assert!(!read, "{size}: {error}");
                    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                }
            }
        }
    }
}
