//! core/db/roots.rs
//!
//! Persistent library-root configuration and root-related cleanup.
//!
//! Removing a root and deleting tracks that are no longer covered by any
//! enabled root happen in one SQLite transaction.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};

use super::Db;
use super::path_to_db_text;
use crate::core::types::TrackId;

impl Db {
    pub fn load_roots(&self) -> Result<Vec<PathBuf>, String> {
        load_enabled_roots(&self.conn)
    }

    pub fn add_root(&self, root: &Path) -> Result<(), String> {
        let root_text = path_to_db_text(root)?;

        self.conn
            .execute(
                r#"
                INSERT INTO library_roots(path, enabled)
                VALUES (?1, 1)
                ON CONFLICT(path) DO UPDATE SET enabled = 1
                "#,
                params![root_text],
            )
            .map_err(|e| e.to_string())?;

        Ok(())
    }

    /// Remove a configured root and atomically delete only tracks beneath it
    /// that no remaining enabled root covers. No filesystem entries are changed.
    ///
    /// Return the surviving roots and the exact deleted IDs after commit. The
    /// GUI uses the same IDs for its count, cached rows and playback state.
    pub fn remove_root(&self, root: &Path) -> Result<(Vec<PathBuf>, HashSet<TrackId>), String> {
        let root_text = path_to_db_text(root)?;
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;

        let removed = tx
            .execute(
                "DELETE FROM library_roots WHERE path = ?1",
                params![root_text],
            )
            .map_err(|e| e.to_string())?;

        let remaining = load_enabled_roots(&tx)?;
        let deleted = if removed == 0 {
            // A repeated request must never delete unrelated cached records.
            HashSet::new()
        } else {
            delete_uncovered_tracks(&tx, root, &remaining)?
        };

        tx.commit().map_err(|e| e.to_string())?;
        Ok((remaining, deleted))
    }
}

fn load_enabled_roots(conn: &Connection) -> Result<Vec<PathBuf>, String> {
    let mut stmt = conn
        .prepare(
            r#"
            SELECT path
            FROM library_roots
            WHERE enabled = 1
            ORDER BY path
            "#,
        )
        .map_err(|e| e.to_string())?;

    let rows = stmt
        .query_map([], |row| {
            let path: String = row.get(0)?;
            Ok(PathBuf::from(path))
        })
        .map_err(|e| e.to_string())?;

    let mut roots = Vec::new();

    for row in rows {
        roots.push(row.map_err(|e| e.to_string())?);
    }

    Ok(roots)
}

/// Use path components, like the scanner, so 'Music' never matches 'Music2'.
/// Finish reading the table before issuing any deletes on this connection.
fn delete_uncovered_tracks(
    conn: &Connection,
    removed_root: &Path,
    remaining_roots: &[PathBuf],
) -> Result<HashSet<TrackId>, String> {
    let mut ids_to_delete = Vec::new();

    {
        let mut stmt = conn
            .prepare("SELECT id, path FROM tracks")
            .map_err(|e| e.to_string())?;

        let rows = stmt
            .query_map([], |row| {
                let id = TrackId(row.get::<_, i64>(0)?);
                let path = PathBuf::from(row.get::<_, String>(1)?);
                Ok((id, path))
            })
            .map_err(|e| e.to_string())?;

        for row in rows {
            let (id, path) = row.map_err(|e| e.to_string())?;

            if !path.starts_with(removed_root) {
                continue;
            }

            let still_covered = remaining_roots.iter().any(|root| path.starts_with(root));

            if !still_covered {
                ids_to_delete.push(id);
            }
        }
    }

    if ids_to_delete.is_empty() {
        return Ok(HashSet::new());
    }

    let mut delete = conn
        .prepare("DELETE FROM tracks WHERE id = ?1")
        .map_err(|e| e.to_string())?;

    let mut deleted = HashSet::with_capacity(ids_to_delete.len());
    for id in ids_to_delete {
        let count = delete.execute(params![id.0]).map_err(|e| e.to_string())?;
        if count != 1 {
            return Err(format!("Could not remove track record {id}"));
        }
        deleted.insert(id);
    }

    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Use the real schema in memory. No music files or user database are opened.
    fn fixture() -> Db {
        let db = Db::open(Path::new(":memory:")).unwrap();
        db.add_root(Path::new("Music")).unwrap();
        db.add_root(Path::new("Music/Albums")).unwrap();
        db.conn
            .execute_batch(
                "INSERT INTO tracks(id, path, present, hidden) VALUES
                (1, 'Music/a.mp3', 1, 0),
                (2, 'Music/Albums/b.mp3', 1, 0),
                (3, 'Music/hidden.mp3', 1, 1),
                (4, 'Music/missing.mp3', 0, 0),
                (5, 'Music2/c.mp3', 1, 0);",
            )
            .unwrap();
        db
    }

    fn ids(db: &Db) -> Vec<i64> {
        let mut stmt = db
            .conn
            .prepare("SELECT id FROM tracks ORDER BY id")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0)).unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }

    #[test]
    fn parent_removal_preserves_child_and_similar_sibling() {
        let db = fixture();
        let (remaining, deleted) = db.remove_root(Path::new("Music")).unwrap();
        assert_eq!(remaining, vec![PathBuf::from("Music/Albums")]);
        assert_eq!(deleted, HashSet::from([TrackId(1), TrackId(3), TrackId(4)]));
        assert_eq!(ids(&db), vec![2, 5]);
    }

    #[test]
    fn removing_a_covered_child_deletes_nothing() {
        let db = fixture();
        let (_, deleted) = db.remove_root(Path::new("Music/Albums")).unwrap();
        assert!(deleted.is_empty());
        assert_eq!(ids(&db), vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn last_root_removal_and_retry_report_exact_counts() {
        let db = fixture();
        db.remove_root(Path::new("Music/Albums")).unwrap();
        let (remaining, deleted) = db.remove_root(Path::new("Music")).unwrap();
        assert!(remaining.is_empty());
        assert_eq!(deleted.len(), 4);
        let (_, repeated) = db.remove_root(Path::new("Music")).unwrap();
        assert!(repeated.is_empty());
        assert_eq!(ids(&db), vec![5]);
    }

    #[test]
    fn disabled_roots_do_not_protect_tracks() {
        let db = fixture();
        db.conn
            .execute(
                "UPDATE library_roots SET enabled = 0 WHERE path = 'Music/Albums'",
                [],
            )
            .unwrap();
        let (remaining, deleted) = db.remove_root(Path::new("Music")).unwrap();
        assert!(remaining.is_empty());
        assert_eq!(deleted.len(), 4);
        assert_eq!(ids(&db), vec![5]);
    }

    #[test]
    fn cleanup_failure_rolls_back_root_and_tracks() {
        let db = fixture();
        let before = db.load_roots().unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER reject_delete BEFORE DELETE ON tracks
             WHEN OLD.id = 4 BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        assert!(db.remove_root(Path::new("Music")).is_err());
        assert_eq!(db.load_roots().unwrap(), before);
        assert_eq!(ids(&db), vec![1, 2, 3, 4, 5]);
    }
}
