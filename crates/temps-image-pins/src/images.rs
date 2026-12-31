// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The pins themselves. `python3 scripts/image_pins.py --update` rewrites the
//! digests from the tags; `--verify` checks that each one can be pulled for
//! both amd64 and arm64. Keep one entry per line: that script reads them.

use crate::{ImageUse, PinnedImage};

macro_rules! pins {
    ($($name:ident = $use:ident $repo:literal $(: $tag:literal)? @ $digest:literal, $purpose:literal;)+) => {
        $(
            #[doc = $purpose]
            pub const $name: PinnedImage = PinnedImage {
                tagged: pins!(@tagged $repo $($tag)?),
                digest: $digest,
                reference: concat!($repo, $(":", $tag,)? "@", $digest),
                used_as: ImageUse::$use,
                purpose: $purpose,
            };
        )+
        /// Every image pinned by this release.
        pub const ALL: &[&PinnedImage] = &[$(&$name),+];
    };
    (@tagged $repo:literal) => { None };
    (@tagged $repo:literal $tag:literal) => { Some(concat!($repo, ":", $tag)) };
}

// Service images: what a managed service runs when its configuration names
// the tag. Only images Temps publishes or picks by default are listed. An
// image an operator chose keeps following its tag.
#[rustfmt::skip]
pins! {
    POSTGRES_WALG_17 = Service "gotempsh/postgres-walg": "17-bookworm" @ "sha256:47292b1930d40ecd3b2f7c8f1785e10179e43f335a5253a4da5975048921d90d", "PostgreSQL 17 with WAL-G";
    POSTGRES_WALG_18 = Service "gotempsh/postgres-walg": "18-bookworm" @ "sha256:99858cee9406ce18510839f126aa11e442819f6af2b54b9ab7205076770d403a", "PostgreSQL 18 with WAL-G, the default for new PostgreSQL services";
    PGVECTOR_WALG_17 = Service "gotempsh/pgvector-walg": "pg17" @ "sha256:06f1c804f6cc9bae4d3a12d5e0fe777fbc31cecebf6cc975d309ca123bd08073", "PostgreSQL 17 with pgvector and WAL-G";
    PGVECTOR_WALG_18 = Service "gotempsh/pgvector-walg": "pg18" @ "sha256:4f2434144be42694e9bfbc972e4a260ca4c880e553abaebce6fe9269528b1770", "PostgreSQL 18 with pgvector and WAL-G";
    TIMESCALEDB_WALG_18 = Service "gotempsh/timescaledb-walg": "pg18" @ "sha256:ccc7987f23be64e2024dc816444913219b581e6412a92c5680797f369dc38a6f", "PostgreSQL 18 with TimescaleDB and WAL-G";
    POSTGRES_HA_18 = Service "gotempsh/postgres-ha": "18-bookworm-walg" @ "sha256:ecc0b5775398641ba77ee946e355133a1eb92c40017f947191c1bba1878518bd", "Members of a highly available PostgreSQL 18 cluster";
    TIMESCALEDB_HA_16 = Service "timescale/timescaledb-ha": "pg16" @ "sha256:05e4d1c1c86203ba6e42b4d4489da0ec9780a7c21c57bebe9ccda3fe0b895192", "Backup and restore of a Temps database on PostgreSQL 16";
    TIMESCALEDB_HA_17 = Service "timescale/timescaledb-ha": "pg17" @ "sha256:c2ae222e787ab773646b332f5bae9530eaaee23506623aa040f74d07fe9b8a42", "Backup and restore of a Temps database on PostgreSQL 17, and TimescaleDB services";
    TIMESCALEDB_HA_18 = Service "timescale/timescaledb-ha": "pg18" @ "sha256:cc6bd9c12357c7434219f0be607d7731fe19a68e529d1d97ac58077505ab1067", "Backup and restore of a Temps database on PostgreSQL 18, and TimescaleDB services";
    MARIADB_WALG = Service "ghcr.io/gotempsh/mariadb-walg" @ "sha256:fa4c9247f82c47ace7c1aa9b77010870f4905bbae57c4f0aa24ae6ba3b6cdbf3", "MariaDB 11.4 with WAL-G, the default for new MariaDB services";
    REDIS_WALG_8 = Service "ghcr.io/gotempsh/redis-walg": "8-trixie" @ "sha256:a0064fc3182a86180937778e99bf5ba4c26b8e4afd03d3f0fd12ffc0318e63cf", "Redis 8 with WAL-G, the default for new Redis services";
    REDIS_WALG_8_BOOKWORM = Service "gotempsh/redis-walg": "8-bookworm" @ "sha256:3a212c5e365818eebfe2ea4acf978551912d90d4861b18016fb76fa2a52577da", "Redis 8 with WAL-G, as services created by earlier releases name it";
    MONGODB_WALG_8 = Service "gotempsh/mongodb-walg": "8.0" @ "sha256:30b83d32ff95a1f6c2f4cc82d6e38eb489dd90c8693894318acd730a8250c130", "MongoDB 8.0 with WAL-G";
    MONGO_LATEST = Service "mongo": "latest" @ "sha256:798193aa1672bb8afd04afd2d1cca5db88e9f2f4a269215e984fbb9ecebcdee5", "MongoDB, the default for new MongoDB services that name no image";
    MONGO_7 = Service "mongo": "7" @ "sha256:2e7d41a1f44c2298ee549ab9be485f1e09fc80864b39d55b2a738d7bd8651208", "MongoDB 7, the default on worker nodes";
    RUSTFS = Service "rustfs/rustfs": "1.0.0" @ "sha256:8cc9801755448b71a786705ce76692c77e14936cccd87cf2fc31842e58f4d1ff", "RustFS, the default for new object storage and blob storage";
    GARAGE = Service "dxflrs/garage": "v2.1.0" @ "sha256:4c9b34c113e61358466e83fd6e7d66e6d18657ede14b776eb78a93ee8da7cf6a", "Garage object storage";
    POSTGRES_14 = Helper "postgres": "14" @ "sha256:c0e9c0e9bac7e4c1834b698217a03ee5c708de30d313c84a506972de0e24b059", "Backs up the database of Temps on PostgreSQL 14 (pg_dump)";
    POSTGRES_15 = Helper "postgres": "15" @ "sha256:dc4093953f104054d485ef4829eb20b7e72d7aec8851de75408333d4002f9dcd", "Backs up the database of Temps on PostgreSQL 15 (pg_dump)";
    POSTGRES_16 = Helper "postgres": "16" @ "sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084", "Backs up the database of Temps on PostgreSQL 16 (pg_dump)";
    POSTGRES_17 = Helper "postgres": "17" @ "sha256:00bac32e99d4924150fa2a55aa5ae7ef0cea493b04f9484af55219ca20152a57", "Backs up the database of Temps on PostgreSQL 17 (pg_dump)";
    POSTGRES_18 = Helper "postgres": "18" @ "sha256:5bf055c7e002b432aea71501b03b09c53097f68e4456a87529efb48637fae579", "Backs up the database of Temps on PostgreSQL 18 (pg_dump)";
    POSTGRES_16_ALPINE = Helper "postgres": "16-alpine" @ "sha256:e7642ac3e515e24afb33f63eb6a21f3326e4c0ae6110129f5ef206ee48502c93", "Copies a PostgreSQL database during an import from another platform";
    MARIADB_11 = Helper "mariadb": "11" @ "sha256:2b25eed044d8a905fc485627cd479a424b44561ae5f5a39b63cc3e89edbb20d8", "Copies a MySQL or MariaDB database during an import from another platform";
    MONGO_7_0 = Helper "mongo": "7.0" @ "sha256:2e7d41a1f44c2298ee549ab9be485f1e09fc80864b39d55b2a738d7bd8651208", "Restores MongoDB backups (mongorestore)";
    MONGODUMP = Helper "mongo": "7.0.39-jammy" @ "sha256:04582c3a144d088f841c446abfc19f79adcefa8bd00ad4a7fb18e27b9585c5d6", "Backs up MongoDB on worker nodes (mongodump)";
    REDIS_RDB = Helper "redis": "7.4.10-alpine" @ "sha256:e7723ff73d963f5cc6d9c4643ea3d989527a402a319239054e9472a7fb9219a2", "Backs up Redis on worker nodes (redis-cli)";
    RUSTFS_CLIENT = Helper "rustfs/rc": "v0.1.36" @ "sha256:ab024bfebee49a750ce886b4c70963ccd9ddaa03f491704a90710641d7a26699", "Copies objects between S3 stores for backups and restores";
    BUSYBOX = Helper "busybox": "latest" @ "sha256:850f8d5ddea5167d5818f023fbbf809d9dcffc9d3c844e597e26b27b401ab7d5", "Copies data between volumes during a PostgreSQL major upgrade, and tests microVM support";
    ALPINE = Helper "alpine": "3.20" @ "sha256:d9e853e87e55526f6b2917df91a2115c36dd7c696a35be12163d44e6e2a4b6bc", "Applies network rules inside the Docker virtual machine on macOS";
    PYTHON = Helper "python": "3.13-slim" @ "sha256:608ead88b4be5e5f73e861b3fc7cc07076c9565a907051140a252e4d7be36534", "Imports data from another Redis server";
    TRIVY = Helper "aquasec/trivy": "0.58.1" @ "sha256:ab70a02200597efa04748f210f793936eb647cbcdb0ea69cc30b226d6f5a22c7", "Scans deployed images for known vulnerabilities";
}
