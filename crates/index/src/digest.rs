//! A hash of every table of an environment, to tell whether two indexes
//! hold the same bytes (#30).
//!
//! The tables are read from the environment itself, so one that nothing
//! opens any more is hashed too. Each table's hash covers its name and
//! every row in key order, each key and value after its length, so no two
//! different tables hash alike by moving bytes between rows.

use bitcoin_hashes::{Hash, HashEngine, sha256};
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};

use crate::IndexError;

/// The hash of one table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDigest {
    /// The table's name.
    pub name: String,
    /// Its rows.
    pub rows: u64,
    /// SHA-256 of its name and rows.
    pub hash: [u8; 32],
}

/// The hash of every named table of `env`, by name.
///
/// # Errors
///
/// Returns an error if a database operation fails.
pub fn tables(env: &Env) -> Result<Vec<TableDigest>, IndexError> {
    let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;

    // Nothing is opened for later: the answer comes back as the abort.
    let answer = env
        .open_databases_and_commit(rtxn, |opener, rtxn| {
            let Some(names) = opener.open_database::<Bytes, Bytes>(rtxn, None)? else {
                return Ok(CommitOrAbort::<(), _>::Abort(Vec::new()));
            };
            let names: Vec<Vec<u8>> = names
                .iter(rtxn)?
                .map(|row| row.map(|(name, _)| name.to_vec()))
                .collect::<Result<_, _>>()?;

            let mut digests = Vec::with_capacity(names.len());
            for name in names {
                let name = String::from_utf8_lossy(&name).into_owned();
                let Some(db) = opener.open_database::<Bytes, Bytes>(rtxn, Some(&name))? else {
                    continue;
                };
                let mut table = TableHasher::new(&name);
                for row in db.iter(rtxn)? {
                    let (key, value) = row?;
                    table.row(key, value);
                }
                digests.push(table.finish());
            }
            Ok::<_, heed::Error>(CommitOrAbort::Abort(digests))
        })
        .map_err(IndexError::Lmdb)?;

    Ok(match answer {
        CommitOrAbort::Abort(digests) => digests,
        CommitOrAbort::Commit(()) => Vec::new(),
    })
}

/// One hash over the hashes of `tables`, in order.
#[must_use]
pub fn all(tables: &[TableDigest]) -> [u8; 32] {
    let mut engine = sha256::Hash::engine();
    for table in tables {
        engine.input(&table.hash);
    }
    sha256::Hash::from_engine(engine).to_byte_array()
}

/// Hashes one table as [`tables`] does, for rows read from anywhere: an
/// engine folder's, laid out as an LMDB index lays them out, hash alike.
pub struct TableHasher {
    name: String,
    rows: u64,
    engine: sha256::HashEngine,
}

impl TableHasher {
    /// A table named `name`, with no row yet.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let mut engine = sha256::Hash::engine();
        add(&mut engine, name.as_bytes());
        Self {
            name: name.to_owned(),
            rows: 0,
            engine,
        }
    }

    /// Adds a row. Rows go in key order.
    pub fn row(&mut self, key: &[u8], value: &[u8]) {
        add(&mut self.engine, key);
        add(&mut self.engine, value);
        self.rows += 1;
    }

    /// The table's hash.
    #[must_use]
    pub fn finish(self) -> TableDigest {
        TableDigest {
            name: self.name,
            rows: self.rows,
            hash: sha256::Hash::from_engine(self.engine).to_byte_array(),
        }
    }
}

/// Adds `bytes` after their length.
fn add(engine: &mut sha256::HashEngine, bytes: &[u8]) {
    engine.input(&(bytes.len() as u64).to_le_bytes());
    engine.input(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(rows: &[(&[u8], &[u8])]) -> (tempfile::TempDir, Env) {
        let dir = tempfile::tempdir().unwrap();
        let env = crate::open_env(dir.path()).unwrap();
        let db = env
            .create_databases_and_commit(env.write_txn().unwrap(), |opener, wtxn| {
                opener
                    .create_database::<Bytes, Bytes>(wtxn, Some("t"))
                    .map(CommitOrAbort::<_, ()>::Commit)
            })
            .unwrap()
            .unwrap_commit();
        let mut wtxn = env.write_txn().unwrap();
        for (key, value) in rows {
            db.put(&mut wtxn, key, value).unwrap();
        }
        wtxn.commit().unwrap();
        (dir, env)
    }

    fn hash_of(rows: &[(&[u8], &[u8])]) -> [u8; 32] {
        let (_dir, env) = env_with(rows);
        let tables = tables(&env).unwrap();
        let table = tables.iter().find(|table| table.name == "t").unwrap();
        assert_eq!(table.rows, rows.len() as u64);
        table.hash
    }

    #[test]
    fn the_same_rows_hash_alike_and_moved_bytes_do_not() {
        let rows: [(&[u8], &[u8]); 2] = [(b"a", b"bc"), (b"d", b"e")];
        assert_eq!(hash_of(&rows), hash_of(&rows));
        assert_ne!(hash_of(&rows), hash_of(&[(b"a", b"b"), (b"d", b"e")]));
        // The same bytes in all, cut differently.
        assert_ne!(hash_of(&rows), hash_of(&[(b"ab", b"c"), (b"d", b"e")]));
        assert_ne!(hash_of(&rows), hash_of(&[(b"a", b"bc")]));
    }

    #[test]
    fn a_read_only_environment_hashes_the_same_and_a_folder_without_one_is_refused() {
        let (dir, env) = env_with(&[(b"k", b"v")]);
        let written = tables(&env).unwrap();
        drop(env);
        let read = crate::open_env_read_only(dir.path()).unwrap();
        assert_eq!(tables(&read).unwrap(), written);

        let empty = tempfile::tempdir().unwrap();
        assert!(crate::open_env_read_only(empty.path()).is_err());
        assert!(!empty.path().join("data.mdb").exists(), "nothing was made");
    }

    #[test]
    fn every_table_is_read_from_the_environment() {
        let (_dir, env) = env_with(&[(b"k", b"v")]);
        let names: Vec<String> = tables(&env).unwrap().into_iter().map(|t| t.name).collect();
        // The metadata the environment is made with, and the table above.
        assert_eq!(names, ["metadata", "t"]);
    }
}
