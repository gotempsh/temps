// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every needle of [`SIGNATURES`], found in one pass over a request.
//!
//! Shield runs the table on every proxied request. Testing each needle with
//! `str::contains` set up a substring searcher per needle per haystack, a few
//! hundred per request, almost all of them finding nothing. The index keys
//! each needle by its first two bytes: a request is scanned once, and only at
//! a position whose two bytes start some needle are those needles compared.

use std::sync::LazyLock;

use crate::{Signature, SIGNATURES};

/// Bits in the two-byte prefix bitmap, one per possible pair.
const PREFIXES: usize = 1 << 16;

pub(crate) struct NeedleIndex {
    /// Every distinct needle; the other fields refer to them by position.
    needles: Vec<&'static [u8]>,
    /// Per signature, per condition, the needles that satisfy it.
    conditions: Vec<Vec<Vec<usize>>>,
    /// Set for each two-byte pair that starts at least one needle.
    starts: Vec<u64>,
    /// `(pair, needle)` for every needle of two bytes or more, sorted.
    by_pair: Vec<(u16, usize)>,
    /// Needles shorter than two bytes, tested with a plain search.
    short: Vec<usize>,
}

pub(crate) static INDEX: LazyLock<NeedleIndex> = LazyLock::new(|| NeedleIndex::new(SIGNATURES));

fn pair(a: u8, b: u8) -> u16 {
    u16::from(a) << 8 | u16::from(b)
}

impl NeedleIndex {
    fn new(signatures: &'static [Signature]) -> Self {
        let mut needles: Vec<&'static [u8]> = Vec::new();
        let mut position = |needle: &'static str| -> usize {
            let bytes = needle.as_bytes();
            match needles.iter().position(|known| *known == bytes) {
                Some(found) => found,
                None => {
                    needles.push(bytes);
                    needles.len() - 1
                }
            }
        };
        let conditions = signatures
            .iter()
            .map(|signature| {
                signature
                    .all
                    .iter()
                    .map(|any| any.iter().map(|needle| position(needle)).collect())
                    .collect()
            })
            .collect();

        let mut starts = vec![0u64; PREFIXES / 64];
        let mut by_pair = Vec::new();
        let mut short = Vec::new();
        for (id, needle) in needles.iter().enumerate() {
            match needle {
                [a, b, ..] => {
                    let key = pair(*a, *b);
                    starts[usize::from(key) / 64] |= 1 << (key % 64);
                    by_pair.push((key, id));
                }
                _ => short.push(id),
            }
        }
        by_pair.sort_unstable();

        Self {
            needles,
            conditions,
            starts,
            by_pair,
            short,
        }
    }

    /// A set with room for every needle, all clear.
    pub(crate) fn empty_set(&self) -> Vec<u64> {
        vec![0; self.needles.len().div_ceil(64)]
    }

    /// Mark in `found` every needle `haystack` contains.
    pub(crate) fn find_all(&self, haystack: &[u8], found: &mut [u64]) {
        for &id in &self.short {
            let needle = self.needles[id];
            if needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle) {
                mark(found, id);
            }
        }
        for (at, window) in haystack.windows(2).enumerate() {
            let key = pair(window[0], window[1]);
            if self.starts[usize::from(key) / 64] & (1 << (key % 64)) == 0 {
                continue;
            }
            let first = self.by_pair.partition_point(|(k, _)| *k < key);
            for &(k, id) in &self.by_pair[first..] {
                if k != key {
                    break;
                }
                if haystack[at..].starts_with(self.needles[id]) {
                    mark(found, id);
                }
            }
        }
    }

    /// The first signature `eligible` accepts whose every condition has a
    /// needle in `found`.
    pub(crate) fn first_satisfied(
        &self,
        found: &[u64],
        eligible: impl Fn(&Signature) -> bool,
    ) -> Option<&'static Signature> {
        SIGNATURES
            .iter()
            .zip(&self.conditions)
            .filter(|(signature, _)| eligible(signature))
            .find(|(_, conditions)| {
                conditions
                    .iter()
                    .all(|any| any.iter().any(|&id| is_marked(found, id)))
            })
            .map(|(signature, _)| signature)
    }
}

fn mark(set: &mut [u64], id: usize) {
    if let Some(word) = set.get_mut(id / 64) {
        *word |= 1 << (id % 64);
    }
}

fn is_marked(set: &[u64], id: usize) -> bool {
    set.get(id / 64)
        .is_some_and(|word| word & (1 << (id % 64)) != 0)
}
