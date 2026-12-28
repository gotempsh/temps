// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;

const DUMP: &str = "-- PostgreSQL database dump\n\
    SET statement_timeout = 0;\n\
    COPY public.projects (id, name) FROM stdin;\n\
    1\tone\n\
    2\t\\N\n\
    \\.\n\
    \n\
    COPY public.secrets (id, \"key\", value) FROM stdin;\n\
    1\tA\ttk1:one\n\
    2\tCOPY public.projects (id) FROM stdin;\tline\\none\\ttab\\\\slash\n\
    3\tB\t\\N\n\
    \\.\n\
    COPY _timescaledb_internal._hyper_1_1_chunk (id, value) FROM stdin;\n\
    \\.\n\
    SELECT 1;\n";

fn read(dump: &str, piece: usize) -> Result<Contents, String> {
    let mut reader = Reader::default();
    for piece in dump.as_bytes().chunks(piece) {
        reader.feed(piece);
    }
    reader.finish()
}

fn values(texts: &[&str]) -> Values {
    let mut values = Values::default();
    for text in texts {
        values.add(&Sha256::digest(text));
    }
    values
}

fn expected() -> Expected {
    let table = |rows, values: &[(&str, Values)]| Table {
        rows,
        values: values
            .iter()
            .map(|(name, values)| (name.to_string(), values.clone()))
            .collect(),
    };
    Expected(Contents(BTreeMap::from([
        ("public.projects".to_string(), table(2, &[])),
        (
            "public.secrets".to_string(),
            table(
                3,
                &[(
                    "value",
                    // In another order than the dump has them.
                    values(&["line\none\ttab\\slash", "tk1:one"]),
                )],
            ),
        ),
        (
            "_timescaledb_internal._hyper_1_1_chunk".to_string(),
            table(0, &[]),
        ),
    ])))
}

#[test]
fn a_whole_dump_holds_what_the_database_does_however_it_is_cut_into_pieces() {
    for piece in [1, 2, 7, 64, DUMP.len()] {
        let found = read(DUMP, piece).unwrap();
        assert_eq!(expected().compare(&found), Ok(()), "pieces of {piece}");
        assert_eq!(found, expected().0);
    }
    assert_eq!(
        (
            expected().tables(),
            expected().rows(),
            expected().sealed_values()
        ),
        (3, 5, 2)
    );
}

#[test]
fn a_dump_that_misses_or_changes_something_does_not_pass() {
    for (from, to, problem) in [
        (
            "1\tone\n",
            "",
            "public.projects has 2 rows and the backup has 1",
        ),
        (
            "tk1:one",
            "tk1:onf",
            "2 values of public.secrets.value are not in the backup as they are stored",
        ),
        (
            "3\tB\t\\N",
            "3\tB\ttk1:new",
            "2 values of public.secrets.value are not in the backup as they are stored",
        ),
        (
            "COPY public.projects (id, name)",
            "COPY public.other (id, name)",
            "public.projects has 2 rows and the backup has 0",
        ),
    ] {
        let dump = DUMP.replacen(from, to, 1);
        assert_ne!(dump, DUMP);
        let found = read(&dump, 100).unwrap();
        assert_eq!(expected().compare(&found), Err(problem.to_string()));
    }
    let cut_off = &DUMP[..DUMP.find("3\tB").unwrap()];
    assert_eq!(
        read(cut_off, 100),
        Err("it ends in the middle of public.secrets".to_string())
    );
}
