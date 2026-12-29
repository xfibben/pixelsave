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
    /// Calidades entre las que elegir (alto de la imagen, lado corto) cuando el estado es `choosing`.
    pub qualities: Vec<u32>,
}

pub struct ClaimedJob {
    pub id: String,
    pub source_url: String,
    /// Calidad elegida. Sin ella el trabajo aun tiene que bajar el video.
    pub quality: Option<u32>,
    pub source_height: Option<u32>,
    pub title: Option<String>,
}

/// Lo que hace falta para entregar la calidad elegida.
pub struct Choice {
    pub quality: u32,
    pub source_height: u32,
    pub title: String,
}

pub struct FinishedFile {
    pub title: String,
    pub filename: String,
    pub content_type: String,
    pub size: u64,
}

const COLUMNS: &str = "id, source_url, platform, status, error_message, title, filename, \
     content_type, file_size_bytes, created_at, updated_at, started_at, completed_at, source_height";

/// Calidades habituales que se ofrecen por debajo de la del video original.
const STANDARD_HEIGHTS: [u32; 6] = [2160, 1440, 1080, 720, 480, 360];

/// La original primero y despues las habituales que queden claramente por debajo, hasta 360p.
pub fn qualities(source_height: u32) -> Vec<u32> {
    let lower = STANDARD_HEIGHTS.into_iter().filter(|height| height * 100 < source_height * 95);
    std::iter::once(source_height).chain(lower).collect()
}

fn read_job(row: &Row) -> Result<Job> {
    let id: String = row.get(0)?;
    let status: String = row.get(3)?;
    let source_height: Option<u32> = row.get(13)?;
    Ok(Job {
        qualities: source_height.filter(|_| status == "choosing").map(qualities).unwrap_or_default(),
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
        // Columnas anadidas despues: las bases de datos ya creadas no las tienen.
        for column in ["source_height INTEGER", "quality INTEGER"] {
            let name = column.split(' ').next().unwrap_or_default();
            let exists: bool = conn.query_row(
                "SELECT COUNT(*) > 0 FROM pragma_table_info('jobs') WHERE name = ?1",
                [name],
                |row| row.get(0),
            )?;
            if !exists {
                conn.execute(&format!("ALTER TABLE jobs ADD COLUMN {column}"), [])?;
            }
        }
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
                 RETURNING id, source_url, quality, source_height, title",
                [stamp(Utc::now())],
                |row| {
                    Ok(ClaimedJob {
                        id: row.get(0)?,
                        source_url: row.get(1)?,
                        quality: row.get(2)?,
                        source_height: row.get(3)?,
                        title: row.get(4)?,
                    })
                },
            )
            .optional()
    }

    /// El video ya esta bajado en su mejor calidad: falta que el usuario elija cual quiere.
    pub fn await_choice(&self, id: &str, title: &str, source_height: u32, size: u64) -> Result<()> {
        self.conn().execute(
            "UPDATE jobs SET status = 'choosing', title = ?2, source_height = ?3, file_size_bytes = ?4,
             updated_at = ?5 WHERE id = ?1",
            params![id, title, source_height, size as i64, stamp(Utc::now())],
        )?;
        Ok(())
    }

    /// Guarda la calidad elegida si el trabajo la estaba esperando. Si hay que convertir el video
    /// vuelve a la cola; si es la original queda en proceso para entregarla al momento.
    pub fn choose(&self, id: &str, client_id: &str, quality: u32) -> Result<Option<Choice>> {
        let conn = self.conn();
        let Some((source_height, title)) = conn
            .query_row(
                "SELECT source_height, title FROM jobs WHERE id = ?1 AND client_id = ?2 AND status = 'choosing'",
                params![id, client_id],
                |row| Ok((row.get::<_, Option<u32>>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let Some(source_height) = source_height.filter(|height| qualities(*height).contains(&quality)) else {
            return Ok(None);
        };
        let status = if quality < source_height { "queued" } else { "processing" };
        conn.execute(
            "UPDATE jobs SET status = ?2, quality = ?3, updated_at = ?4 WHERE id = ?1 AND status = 'choosing'",
            params![id, status, quality, stamp(Utc::now())],
        )?;
        Ok(Some(Choice { quality, source_height, title: title.unwrap_or_default() }))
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
            "UPDATE jobs SET status = 'failed', error_message = 'El servidor se reinició durante la descarga',
             updated_at = ?1, completed_at = ?1 WHERE status = 'processing' AND attempts >= 2",
            [&now],
        )?;
        conn.execute("UPDATE jobs SET status = 'queued', updated_at = ?1 WHERE status = 'processing'", [&now])?;
        Ok(())
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        self.conn().execute("DELETE FROM jobs WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Borra los trabajos terminados antes de `cutoff` y devuelve sus ids para eliminar los archivos.
    pub fn purge_before(&self, cutoff: DateTime<Utc>) -> Result<Vec<String>> {
        self.conn()
            .prepare(
                "DELETE FROM jobs WHERE (status IN ('completed', 'failed') AND completed_at < ?1)
                 OR (status = 'choosing' AND updated_at < ?1) RETURNING id",
            )?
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
        let done = db.get(&second.id, "b").unwrap().unwrap();
        assert_eq!(done.file_size_bytes, Some(9));
        assert!(done.download_url.is_some());
        assert!(db.claim_next().unwrap().is_none());

        assert_eq!(db.purge_before(Utc::now()).unwrap().len(), 2);
        db.delete(&second.id).unwrap();
    }

    #[test]
    fn choosing_a_quality() {
        let db = Db::open(Path::new(":memory:")).unwrap();
        let job = db.create("a", "https://x.com/a/status/1", "x").unwrap();
        db.claim_next().unwrap();
        db.await_choice(&job.id, "video", 1080, 99).unwrap();
        assert_eq!(db.get(&job.id, "a").unwrap().unwrap().qualities, [1080, 720, 480, 360]);

        assert!(db.choose(&job.id, "b", 720).unwrap().is_none(), "otro cliente no puede elegir");
        assert!(db.choose(&job.id, "a", 999).unwrap().is_none(), "solo calidades ofrecidas");
        let choice = db.choose(&job.id, "a", 720).unwrap().unwrap();
        assert_eq!((choice.quality, choice.source_height, choice.title.as_str()), (720, 1080, "video"));
        assert!(db.choose(&job.id, "a", 480).unwrap().is_none(), "se elige una sola vez");

        let claimed = db.claim_next().unwrap().unwrap();
        assert_eq!((claimed.quality, claimed.source_height), (Some(720), Some(1080)));
    }

    #[test]
    fn offered_qualities() {
        assert_eq!(qualities(1080), [1080, 720, 480, 360]);
        assert_eq!(qualities(1088), [1088, 720, 480, 360]);
        assert_eq!(qualities(2160), [2160, 1440, 1080, 720, 480, 360]);
        assert_eq!(qualities(640), [640, 480, 360]);
        assert_eq!(qualities(360), [360]);
        assert_eq!(qualities(240), [240]);
    }
}
