use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Result, Row, params};
use serde::Serialize;
use uuid::Uuid;

/// SQLite hace tambien de cola: los trabajos `queued` se reclaman por orden de llegada.
#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

#[derive(Serialize)]
pub struct Job {
    pub id: String,
    pub source_url: String,
    pub platform: String,
    pub status: String,
    pub error_message: Option<String>,
    pub title: Option<String>,
    pub filename: Option<String>,
    pub content_type: Option<String>,
    pub file_size_bytes: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub download_url: Option<String>,
}

pub struct ClaimedJob {
    pub id: String,
    pub source_url: String,
}

pub struct FinishedFile {
    pub title: String,
    pub filename: String,
    pub content_type: String,
    pub size: u64,
}

const COLUMNS: &str = "id, source_url, platform, status, error_message, title, filename, \
     content_type, file_size_bytes, created_at, updated_at, started_at, completed_at";

fn read_job(row: &Row) -> Result<Job> {
    let id: String = row.get(0)?;
    let status: String = row.get(3)?;
    Ok(Job {
        download_url: (status == "completed").then(|| format!("/api/v1/jobs/{id}/download")),
        id,
        source_url: row.get(1)?,
        platform: row.get(2)?,
        status,
        error_message: row.get(4)?,
        title: row.get(5)?,
        filename: row.get(6)?,
        content_type: row.get(7)?,
        file_size_bytes: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        started_at: row.get(11)?,
        completed_at: row.get(12)?,
    })
}

/// Formato de ancho fijo para que el orden alfabetico sea el cronologico.
fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Micros, true)
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS jobs (
                id TEXT PRIMARY KEY,
                client_id TEXT NOT NULL,
                source_url TEXT NOT NULL,
                platform TEXT NOT NULL,
                status TEXT NOT NULL,
                error_message TEXT,
                title TEXT,
                filename TEXT,
                content_type TEXT,
                file_size_bytes INTEGER,
                attempts INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                started_at TEXT,
                completed_at TEXT
            );
            CREATE INDEX IF NOT EXISTS jobs_client ON jobs (client_id, created_at);
            CREATE INDEX IF NOT EXISTS jobs_status ON jobs (status, created_at);",
        )?;
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn create(&self, client_id: &str, source_url: &str, platform: &str) -> Result<Job> {
        self.conn().query_row(
            &format!(
                "INSERT INTO jobs (id, client_id, source_url, platform, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?5) RETURNING {COLUMNS}"
            ),
            params![Uuid::new_v4().to_string(), client_id, source_url, platform, stamp(Utc::now())],
            read_job,
        )
    }

    pub fn list(&self, client_id: &str, limit: u32) -> Result<Vec<Job>> {
        self.conn()
            .prepare(&format!(
                "SELECT {COLUMNS} FROM jobs WHERE client_id = ?1 ORDER BY created_at DESC LIMIT ?2"
            ))?
            .query_map(params![client_id, limit], read_job)?
            .collect()
    }

    pub fn get(&self, id: &str, client_id: &str) -> Result<Option<Job>> {
        self.conn()
            .query_row(
                &format!("SELECT {COLUMNS} FROM jobs WHERE id = ?1 AND client_id = ?2"),
                params![id, client_id],
                read_job,
            )
            .optional()
    }

    pub fn claim_next(&self) -> Result<Option<ClaimedJob>> {
        self.conn()
            .query_row(
                "UPDATE jobs SET status = 'processing', attempts = attempts + 1, started_at = ?1, updated_at = ?1
                 WHERE id = (SELECT id FROM jobs WHERE status = 'queued' ORDER BY created_at LIMIT 1)
                 RETURNING id, source_url",
                [stamp(Utc::now())],
                |row| Ok(ClaimedJob { id: row.get(0)?, source_url: row.get(1)? }),
            )
            .optional()
    }

    pub fn complete(&self, id: &str, file: &FinishedFile) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET status = 'completed', error_message = NULL, title = ?2, filename = ?3,
             content_type = ?4, file_size_bytes = ?5, updated_at = ?6, completed_at = ?6 WHERE id = ?1",
            params![id, file.title, file.filename, file.content_type, file.size as i64, stamp(Utc::now())],
        )?;
        Ok(())
    }

    pub fn fail(&self, id: &str, message: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET status = 'failed', error_message = ?2, updated_at = ?3, completed_at = ?3 WHERE id = ?1",
            params![id, message, stamp(Utc::now())],
        )?;
        Ok(())
    }

    /// Tras un reinicio, los trabajos a medias vuelven a la cola una sola vez, para que
    /// uno que tumbe el proceso no lo haga en bucle.
    pub fn recover_interrupted(&self) -> Result<()> {
        let now = stamp(Utc::now());
        let conn = self.conn();
        conn.execute(
            "UPDATE jobs SET status = 'failed', error_message = 'El servidor se reinicio durante la descarga',
             updated_at = ?1, completed_at = ?1 WHERE status = 'processing' AND attempts >= 2",
            [&now],
        )?;
        conn.execute("UPDATE jobs SET status = 'queued', updated_at = ?1 WHERE status = 'processing'", [&now])?;
        Ok(())
    }

    /// Borra los trabajos caducados y devuelve sus ids para eliminar los archivos.
    pub fn purge_before(&self, cutoff: DateTime<Utc>) -> Result<Vec<String>> {
        self.conn()
            .prepare("DELETE FROM jobs WHERE created_at < ?1 AND status <> 'processing' RETURNING id")?
            .query_map([stamp(cutoff)], |row| row.get(0))?
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_lifecycle() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let first = db.create("a", "https://example.com/1", "generic").unwrap();
        let second = db.create("b", "https://example.com/2", "generic").unwrap();

        assert_eq!(db.claim_next().unwrap().unwrap().id, first.id);
        assert!(db.get(&second.id, "a").unwrap().is_none(), "un cliente no ve trabajos de otro");

        // Primer reinicio: vuelve a la cola. Segundo: se da por fallido.
        db.recover_interrupted().unwrap();
        assert_eq!(db.claim_next().unwrap().unwrap().id, first.id);
        db.recover_interrupted().unwrap();
        assert_eq!(db.get(&first.id, "a").unwrap().unwrap().status, "failed");

        assert_eq!(db.claim_next().unwrap().unwrap().id, second.id);
        let file = FinishedFile { title: "t".into(), filename: "t.mp4".into(), content_type: "video/mp4".into(), size: 9 };
        db.complete(&second.id, &file).unwrap();
        let done = &db.list("b", 20).unwrap()[0];
        assert_eq!(done.file_size_bytes, Some(9));
        assert!(done.download_url.is_some());
        assert!(db.claim_next().unwrap().is_none());

        assert_eq!(db.purge_before(Utc::now()).unwrap().len(), 2);
    }
}
