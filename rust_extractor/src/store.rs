use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

const SCHEMA_VERSION: i32 = 3;

const USER_COLUMNS: &str = "id, username, display_name, created_at, discord_id, discord_username, discord_avatar, has_password, rpc_token_hash IS NOT NULL";

const CREATE_SCHEMA: &str = "
    CREATE TABLE users (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        username TEXT NOT NULL,
        password_phc TEXT NOT NULL,
        display_name TEXT NOT NULL,
        created_at INTEGER NOT NULL,
        discord_id TEXT,
        discord_username TEXT,
        discord_avatar TEXT,
        has_password INTEGER NOT NULL DEFAULT 1,
        rpc_token_hash BLOB
    );
    CREATE UNIQUE INDEX users_username_lower ON users(lower(username));
    CREATE UNIQUE INDEX users_discord_id ON users(discord_id) WHERE discord_id IS NOT NULL;
    CREATE UNIQUE INDEX users_rpc_token_hash ON users(rpc_token_hash) WHERE rpc_token_hash IS NOT NULL;
    CREATE TABLE sessions (
        token_hash BLOB PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        expires_at INTEGER NOT NULL
    );
    CREATE INDEX sessions_user_id ON sessions(user_id);
    CREATE TABLE favorites (
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        film_id TEXT NOT NULL,
        film_json TEXT NOT NULL,
        saved_at INTEGER NOT NULL,
        PRIMARY KEY(user_id, film_id)
    );
    CREATE INDEX favorites_newest ON favorites(user_id, saved_at DESC);
    CREATE TABLE progress (
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        film_id TEXT NOT NULL,
        episode_slug TEXT NOT NULL,
        episode_name TEXT NOT NULL,
        film_json TEXT NOT NULL,
        position REAL NOT NULL,
        duration REAL NOT NULL,
        updated_at INTEGER NOT NULL,
        PRIMARY KEY(user_id, film_id, episode_slug)
    );
    CREATE INDEX progress_updated ON progress(user_id, updated_at DESC);
    CREATE TABLE presence (
        user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
        film_id TEXT NOT NULL,
        film_title TEXT NOT NULL,
        film_poster TEXT NOT NULL,
        episode_slug TEXT NOT NULL,
        episode_name TEXT NOT NULL,
        position REAL NOT NULL,
        duration REAL NOT NULL,
        playing INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
";

const MIGRATE_V2_TO_V3: &str = "
    ALTER TABLE users ADD COLUMN discord_id TEXT;
    ALTER TABLE users ADD COLUMN discord_username TEXT;
    ALTER TABLE users ADD COLUMN discord_avatar TEXT;
    ALTER TABLE users ADD COLUMN has_password INTEGER NOT NULL DEFAULT 1;
    ALTER TABLE users ADD COLUMN rpc_token_hash BLOB;
    CREATE UNIQUE INDEX IF NOT EXISTS users_discord_id ON users(discord_id) WHERE discord_id IS NOT NULL;
    CREATE UNIQUE INDEX IF NOT EXISTS users_rpc_token_hash ON users(rpc_token_hash) WHERE rpc_token_hash IS NOT NULL;
    CREATE TABLE IF NOT EXISTS presence (
        user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
        film_id TEXT NOT NULL,
        film_title TEXT NOT NULL,
        film_poster TEXT NOT NULL,
        episode_slug TEXT NOT NULL,
        episode_name TEXT NOT NULL,
        position REAL NOT NULL,
        duration REAL NOT NULL,
        playing INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
";

#[derive(Debug)]
pub enum StoreError {
    Sqlite,
    Unavailable,
    Conflict,
}

impl From<rusqlite::Error> for StoreError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Sqlite
    }
}

#[derive(Clone)]
pub struct AccountStore {
    connection: Arc<Mutex<Connection>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DiscordProfile {
    pub id: String,
    pub username: String,
    pub avatar: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub display_name: String,
    pub created_at: i64,
    pub discord: Option<DiscordProfile>,
    pub has_password: bool,
    pub has_rpc_token: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct WatchingPresence {
    pub film_id: String,
    pub film_title: String,
    pub film_poster: String,
    pub episode_slug: String,
    pub episode_name: String,
    pub position: f64,
    pub duration: f64,
    pub playing: bool,
    pub updated_at: i64,
}

#[derive(Clone, Debug)]
pub struct UserRecord {
    pub user: User,
    pub password_phc: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Favorite {
    pub film: serde_json::Value,
    pub saved_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Progress {
    pub film: serde_json::Value,
    pub episode: Episode,
    pub position: f64,
    pub duration: f64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Episode {
    pub slug: String,
    pub name: String,
}

impl AccountStore {
    pub fn open(data_dir: &Path) -> Result<Self, StoreError> {
        fs::create_dir_all(data_dir).map_err(|_| StoreError::Unavailable)?;
        let path = data_dir.join("accounts.db");
        let connection = Connection::open(path)?;
        Self::configure(connection)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self, StoreError> {
        Self::configure(Connection::open_in_memory()?)
    }

    fn configure(connection: Connection) -> Result<Self, StoreError> {
        connection.pragma_update(None, "journal_mode", "WAL")?;
        // A removed row is overwritten with zeros. By default SQLite only marks its space as
        // free, and what a viewer asked to forget would stay readable in the file.
        connection.pragma_update(None, "secure_delete", "ON")?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        match version {
            0 => connection.execute_batch(&format!(
                "BEGIN; {CREATE_SCHEMA} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
            ))?,
            // Version 1 has the same tables but removed rows without overwriting them. The
            // file is rebuilt once, which drops the free space those rows still sit in.
            1 => {
                connection.execute_batch("VACUUM;")?;
                connection.execute_batch(&format!(
                    "BEGIN; {MIGRATE_V2_TO_V3} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
                ))?;
            }
            2 => connection.execute_batch(&format!(
                "BEGIN; {MIGRATE_V2_TO_V3} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
            ))?,
            SCHEMA_VERSION => {}
            _ => return Err(StoreError::Unavailable),
        }
        empty_write_ahead_log(&connection);
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    pub fn is_open(&self) -> bool {
        self.connection.lock().is_ok()
    }

    pub fn create_user(
        &self,
        username: &str,
        password_phc: &str,
        display_name: &str,
        created_at: i64,
    ) -> Result<User, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let changed = connection.execute(
            "INSERT INTO users (username, password_phc, display_name, created_at, has_password) VALUES (?1, ?2, ?3, ?4, 1) ON CONFLICT DO NOTHING",
            params![username, password_phc, display_name, created_at],
        )?;
        if changed == 0 {
            return Err(StoreError::Conflict);
        }
        let id = connection.last_insert_rowid();
        Ok(User {
            id,
            username: username.to_string(),
            display_name: display_name.to_string(),
            created_at,
            discord: None,
            has_password: true,
            has_rpc_token: false,
        })
    }

    pub fn find_user(&self, username: &str) -> Result<Option<UserRecord>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let sql = format!(
            "SELECT {USER_COLUMNS}, password_phc FROM users WHERE lower(username) = lower(?1)"
        );
        connection
            .query_row(&sql, params![username], |row| {
                Ok(UserRecord {
                    user: user_from_row(row)?,
                    password_phc: row.get(9)?,
                })
            })
            .optional()
            .map_err(StoreError::from)
    }

    pub fn find_user_by_discord_id(&self, discord_id: &str) -> Result<Option<User>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE discord_id = ?1");
        connection
            .query_row(&sql, params![discord_id], user_from_row)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn create_discord_user(
        &self,
        preferred_username: &str,
        display_name: &str,
        discord: &DiscordProfile,
        created_at: i64,
    ) -> Result<User, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let existing_discord: Option<i64> = connection
            .query_row(
                "SELECT id FROM users WHERE discord_id = ?1",
                params![&discord.id],
                |row| row.get(0),
            )
            .optional()?;
        if existing_discord.is_some() {
            return Err(StoreError::Conflict);
        }

        let mut base: String = preferred_username
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
            .take(32)
            .collect();
        if base.len() < 3 {
            base = "discord".to_string();
        }
        let clean_display: String = display_name.trim().chars().take(40).collect();

        let mut candidates = Vec::with_capacity(51);
        candidates.push(base.clone());
        for attempt in 1..=50_u32 {
            let suffix = format!("_{attempt}");
            let prefix_len = 32_usize.saturating_sub(suffix.len());
            candidates.push(format!("{}{suffix}", &base[..base.len().min(prefix_len)]));
        }
        for _ in 0..16 {
            let mut random = [0_u8; 4];
            if getrandom::getrandom(&mut random).is_ok() {
                let hex: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
                let suffix = format!("_{hex}");
                let prefix_len = 32_usize.saturating_sub(suffix.len());
                candidates.push(format!("{}{suffix}", &base[..base.len().min(prefix_len)]));
            }
        }

        for candidate in candidates {
            let final_display = if clean_display.is_empty() {
                candidate.as_str()
            } else {
                clean_display.as_str()
            };
            let changed = connection.execute(
                "INSERT INTO users (username, password_phc, display_name, created_at, discord_id, discord_username, discord_avatar, has_password)
                 VALUES (?1, '', ?2, ?3, ?4, ?5, ?6, 0) ON CONFLICT DO NOTHING",
                params![
                    &candidate,
                    final_display,
                    created_at,
                    &discord.id,
                    &discord.username,
                    &discord.avatar,
                ],
            )?;
            if changed > 0 {
                let id = connection.last_insert_rowid();
                let display_name = final_display.to_string();
                return Ok(User {
                    id,
                    username: candidate,
                    display_name,
                    created_at,
                    discord: Some(discord.clone()),
                    has_password: false,
                    has_rpc_token: false,
                });
            }
        }
        Err(StoreError::Conflict)
    }

    pub fn link_discord(
        &self,
        user_id: i64,
        discord: &DiscordProfile,
    ) -> Result<Option<User>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let owner: Option<i64> = connection
            .query_row(
                "SELECT id FROM users WHERE discord_id = ?1",
                params![&discord.id],
                |row| row.get(0),
            )
            .optional()?;
        if owner.is_some_and(|id| id != user_id) {
            return Err(StoreError::Conflict);
        }
        connection.execute(
            "UPDATE users SET discord_id = ?1, discord_username = ?2, discord_avatar = ?3 WHERE id = ?4",
            params![&discord.id, &discord.username, &discord.avatar, user_id],
        )?;
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1");
        connection
            .query_row(&sql, params![user_id], user_from_row)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn unlink_discord(&self, user_id: i64) -> Result<Option<User>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "UPDATE users SET discord_id = NULL, discord_username = NULL, discord_avatar = NULL WHERE id = ?1",
            params![user_id],
        )?;
        empty_write_ahead_log(&connection);
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1");
        connection
            .query_row(&sql, params![user_id], user_from_row)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn set_rpc_token_hash(
        &self,
        user_id: i64,
        hash: Option<&[u8]>,
    ) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "UPDATE users SET rpc_token_hash = ?1 WHERE id = ?2",
            params![hash, user_id],
        )?;
        if hash.is_none() {
            empty_write_ahead_log(&connection);
        }
        Ok(())
    }

    pub fn find_user_by_rpc_token(&self, hash: &[u8]) -> Result<Option<User>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE rpc_token_hash = ?1");
        connection
            .query_row(&sql, params![hash], user_from_row)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn upsert_presence(
        &self,
        user_id: i64,
        presence: &WatchingPresence,
    ) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "INSERT INTO presence (user_id, film_id, film_title, film_poster, episode_slug, episode_name, position, duration, playing, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(user_id) DO UPDATE SET
                 film_id = excluded.film_id,
                 film_title = excluded.film_title,
                 film_poster = excluded.film_poster,
                 episode_slug = excluded.episode_slug,
                 episode_name = excluded.episode_name,
                 position = excluded.position,
                 duration = excluded.duration,
                 playing = excluded.playing,
                 updated_at = excluded.updated_at",
            params![
                user_id,
                &presence.film_id,
                &presence.film_title,
                &presence.film_poster,
                &presence.episode_slug,
                &presence.episode_name,
                presence.position,
                presence.duration,
                if presence.playing { 1_i64 } else { 0_i64 },
                presence.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn clear_presence(&self, user_id: i64) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute("DELETE FROM presence WHERE user_id = ?1", params![user_id])?;
        empty_write_ahead_log(&connection);
        Ok(())
    }

    pub fn get_presence(&self, user_id: i64) -> Result<Option<WatchingPresence>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection
            .query_row(
                "SELECT film_id, film_title, film_poster, episode_slug, episode_name, position, duration, playing, updated_at
                 FROM presence WHERE user_id = ?1",
                params![user_id],
                |row| {
                    Ok(WatchingPresence {
                        film_id: row.get(0)?,
                        film_title: row.get(1)?,
                        film_poster: row.get(2)?,
                        episode_slug: row.get(3)?,
                        episode_name: row.get(4)?,
                        position: row.get(5)?,
                        duration: row.get(6)?,
                        playing: row.get::<_, i64>(7)? != 0,
                        updated_at: row.get(8)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn set_display_name(
        &self,
        user_id: i64,
        display_name: &str,
    ) -> Result<Option<User>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "UPDATE users SET display_name = ?1 WHERE id = ?2",
            params![display_name, user_id],
        )?;
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1");
        connection
            .query_row(&sql, params![user_id], user_from_row)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn update_password(
        &self,
        user_id: i64,
        keep_token_hash: &[u8],
        password_phc: &str,
    ) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "UPDATE users SET password_phc = ?1, has_password = 1 WHERE id = ?2",
            params![password_phc, user_id],
        )?;
        connection.execute(
            "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
            params![user_id, keep_token_hash],
        )?;
        Ok(())
    }

    pub fn create_session(
        &self,
        token_hash: &[u8],
        user_id: i64,
        expires_at: i64,
    ) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        // Sessions that ran out are only ever seen again by chance, so each sign-in sweeps
        // them; the table then holds live sessions only.
        connection.execute(
            "DELETE FROM sessions WHERE expires_at <= CAST(strftime('%s', 'now') AS INTEGER)",
            [],
        )?;
        connection.execute(
            "INSERT INTO sessions (token_hash, user_id, expires_at) VALUES (?1, ?2, ?3)",
            params![token_hash, user_id, expires_at],
        )?;
        Ok(())
    }

    pub fn session_user(&self, token_hash: &[u8], now: i64) -> Result<Option<User>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let row = connection
            .query_row(
                "SELECT user_id, expires_at FROM sessions WHERE token_hash = ?1",
                params![token_hash],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        let Some((user_id, expires_at)) = row else {
            return Ok(None);
        };
        if expires_at <= now {
            connection.execute(
                "DELETE FROM sessions WHERE token_hash = ?1",
                params![token_hash],
            )?;
            return Ok(None);
        }
        let sql = format!("SELECT {USER_COLUMNS} FROM users WHERE id = ?1");
        connection
            .query_row(&sql, params![user_id], user_from_row)
            .optional()
            .map_err(StoreError::from)
    }

    pub fn delete_session(&self, token_hash: &[u8]) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            params![token_hash],
        )?;
        Ok(())
    }

    pub fn list_favorites(&self, user_id: i64) -> Result<Vec<Favorite>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let mut statement = connection.prepare(
            "SELECT film_json, saved_at FROM favorites WHERE user_id = ?1 ORDER BY saved_at DESC, film_id DESC",
        )?;
        let rows = statement.query_map(params![user_id], |row| {
            let film_json: String = row.get(0)?;
            Ok(Favorite {
                film: serde_json::from_str(&film_json).unwrap_or(serde_json::Value::Null),
                saved_at: row.get(1)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)
    }

    pub fn save_favorite(
        &self,
        user_id: i64,
        film_id: &str,
        film_json: &str,
        saved_at: i64,
    ) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let existing: Option<i64> = connection
            .query_row(
                "SELECT 1 FROM favorites WHERE user_id = ?1 AND film_id = ?2",
                params![user_id, film_id],
                |row| row.get(0),
            )
            .optional()?;
        if existing.is_none() {
            let count: i64 = connection.query_row(
                "SELECT COUNT(*) FROM favorites WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )?;
            if count >= 500 {
                return Err(StoreError::Conflict);
            }
        }
        connection.execute(
            "INSERT INTO favorites (user_id, film_id, film_json, saved_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_id, film_id) DO UPDATE SET film_json = excluded.film_json, saved_at = excluded.saved_at",
            params![user_id, film_id, film_json, saved_at],
        )?;
        Ok(())
    }

    pub fn remove_favorite(&self, user_id: i64, film_id: &str) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "DELETE FROM favorites WHERE user_id = ?1 AND film_id = ?2",
            params![user_id, film_id],
        )?;
        empty_write_ahead_log(&connection);
        Ok(())
    }

    pub fn upsert_progress(
        &self,
        user_id: i64,
        film_id: &str,
        film_json: &str,
        episode: &Episode,
        position: f64,
        duration: f64,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "INSERT INTO progress (user_id, film_id, episode_slug, episode_name, film_json, position, duration, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(user_id, film_id, episode_slug) DO UPDATE SET episode_name = excluded.episode_name,
             film_json = excluded.film_json, position = excluded.position, duration = excluded.duration, updated_at = excluded.updated_at",
            params![user_id, film_id, episode.slug, episode.name, film_json, position, duration, updated_at],
        )?;
        connection.execute(
            "DELETE FROM progress WHERE user_id = ?1 AND rowid IN
             (SELECT rowid FROM progress WHERE user_id = ?1 ORDER BY updated_at DESC, rowid DESC LIMIT -1 OFFSET 2000)",
            params![user_id],
        )?;
        Ok(())
    }

    pub fn list_progress(
        &self,
        user_id: i64,
        film_id: Option<&str>,
    ) -> Result<Vec<Progress>, StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        let sql = if film_id.is_some() {
            "SELECT film_json, episode_slug, episode_name, position, duration, updated_at FROM progress WHERE user_id = ?1 AND film_id = ?2 ORDER BY updated_at DESC, rowid DESC"
        } else {
            "SELECT film_json, episode_slug, episode_name, position, duration, updated_at FROM progress WHERE user_id = ?1 ORDER BY updated_at DESC, rowid DESC"
        };
        let mut statement = connection.prepare(sql)?;
        let rows = if let Some(film_id) = film_id {
            statement.query_map(params![user_id, film_id], progress_from_row)?
        } else {
            statement.query_map(params![user_id], progress_from_row)?
        };
        let mut entries = rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)?;
        if film_id.is_none() {
            let mut seen = std::collections::HashSet::new();
            entries.retain(|entry| {
                entry
                    .film
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| seen.insert(id.to_string()))
            });
            entries.truncate(100);
        }
        Ok(entries)
    }

    pub fn delete_progress(&self, user_id: i64, film_id: &str) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute(
            "DELETE FROM progress WHERE user_id = ?1 AND film_id = ?2",
            params![user_id, film_id],
        )?;
        empty_write_ahead_log(&connection);
        Ok(())
    }

    /// Removes every saved position of one account, listed in the client or not.
    pub fn clear_progress(&self, user_id: i64) -> Result<(), StoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(|_| StoreError::Unavailable)?;
        connection.execute("DELETE FROM progress WHERE user_id = ?1", params![user_id])?;
        empty_write_ahead_log(&connection);
        Ok(())
    }
}

/// Folds the write-ahead log into the database file and truncates it. The log keeps each page
/// as it was before a change, so until this runs a removed row is still on disk there.
fn empty_write_ahead_log(connection: &Connection) {
    // Best effort: the change itself is already committed, and the next call tries again.
    let _ = connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
}

fn user_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<User> {
    let discord_id: Option<String> = row.get(4)?;
    let discord_username: Option<String> = row.get(5)?;
    let discord_avatar: Option<String> = row.get(6)?;
    let has_password: i64 = row.get(7)?;
    let has_rpc_token: i64 = row.get(8)?;
    let discord = discord_id.map(|id| DiscordProfile {
        id,
        username: discord_username.unwrap_or_default(),
        avatar: discord_avatar,
    });
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        display_name: row.get(2)?,
        created_at: row.get(3)?,
        discord,
        has_password: has_password != 0,
        has_rpc_token: has_rpc_token != 0,
    })
}

fn progress_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Progress> {
    let film_json: String = row.get(0)?;
    Ok(Progress {
        film: serde_json::from_str(&film_json).unwrap_or(serde_json::Value::Null),
        episode: Episode {
            slug: row.get(1)?,
            name: row.get(2)?,
        },
        position: row.get(3)?,
        duration: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_and_limits_work() {
        let store = AccountStore::in_memory().expect("store");
        let user = store.create_user("Alice", "phc", "Alice", 1).expect("user");
        for index in 0..501 {
            let film = serde_json::json!({"id": format!("f{index}")}).to_string();
            let result = store.save_favorite(user.id, &format!("f{index}"), &film, index);
            if index < 500 {
                result.expect("favorite");
            } else {
                assert!(matches!(result, Err(StoreError::Conflict)));
            }
        }
        assert_eq!(store.list_favorites(user.id).expect("favorites").len(), 500);
    }

    /// A directory under the system temp dir, removed when the test ends.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("avs-store-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Whether the text occurs anywhere in the database file or its write-ahead log.
    fn on_disk(dir: &Path, text: &str) -> bool {
        ["accounts.db", "accounts.db-wal"].iter().any(|name| {
            fs::read(dir.join(name)).is_ok_and(|bytes| {
                bytes
                    .windows(text.len())
                    .any(|window| window == text.as_bytes())
            })
        })
    }

    fn episode(slug: &str) -> Episode {
        Episode {
            slug: slug.to_string(),
            name: slug.to_string(),
        }
    }

    #[test]
    fn removed_history_and_saved_films_leave_nothing_on_disk() {
        let dir = TempDir::new("removed");
        let store = AccountStore::open(&dir.0).expect("store");
        let user = store.create_user("Alice", "phc", "Alice", 1).expect("user");
        for (film, title, at) in [
            ("film-one-marker", r#"{"title":"title-one-marker"}"#, 1),
            ("film-two-marker", r#"{"title":"title-two-marker"}"#, 2),
        ] {
            store
                .upsert_progress(user.id, film, title, &episode("tap-01"), 10.0, 100.0, at)
                .expect("progress");
        }
        store
            .save_favorite(
                user.id,
                "film-saved-marker",
                r#"{"title":"title-saved-marker"}"#,
                3,
            )
            .expect("favorite");
        // The probe sees rows that are stored, so the checks below mean something.
        assert!(on_disk(&dir.0, "title-one-marker"));

        store
            .delete_progress(user.id, "film-one-marker")
            .expect("delete");
        assert!(!on_disk(&dir.0, "one-marker"));
        assert!(on_disk(&dir.0, "title-two-marker"));

        store.clear_progress(user.id).expect("clear");
        assert!(!on_disk(&dir.0, "two-marker"));

        store
            .remove_favorite(user.id, "film-saved-marker")
            .expect("remove");
        assert!(!on_disk(&dir.0, "saved-marker"));
    }

    #[test]
    fn clearing_history_spares_other_accounts_and_saved_films() {
        let store = AccountStore::in_memory().expect("store");
        let alice = store.create_user("Alice", "phc", "Alice", 1).expect("user");
        let bob = store.create_user("Bob", "phc", "Bob", 1).expect("user");
        for (user, film) in [(&alice, "a1"), (&alice, "a2"), (&bob, "b1")] {
            // The listing reads the film id out of the stored JSON, as the API writes it.
            let json = format!(r#"{{"id":"{film}"}}"#);
            store
                .upsert_progress(user.id, film, &json, &episode("tap-01"), 10.0, 100.0, 1)
                .expect("progress");
        }
        store
            .save_favorite(alice.id, "a1", "{}", 1)
            .expect("favorite");

        store.clear_progress(alice.id).expect("clear");

        assert!(store
            .list_progress(alice.id, None)
            .expect("list")
            .is_empty());
        assert_eq!(store.list_progress(bob.id, None).expect("list").len(), 1);
        assert_eq!(store.list_favorites(alice.id).expect("favorites").len(), 1);
    }

    const LEGACY_V1_V2_SCHEMA: &str = "
        CREATE TABLE users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            username TEXT NOT NULL,
            password_phc TEXT NOT NULL,
            display_name TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        CREATE UNIQUE INDEX users_username_lower ON users(lower(username));
        CREATE TABLE sessions (
            token_hash BLOB PRIMARY KEY,
            user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            expires_at INTEGER NOT NULL
        );
        CREATE INDEX sessions_user_id ON sessions(user_id);
        CREATE TABLE favorites (
            user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            film_id TEXT NOT NULL,
            film_json TEXT NOT NULL,
            saved_at INTEGER NOT NULL,
            PRIMARY KEY(user_id, film_id)
        );
        CREATE INDEX favorites_newest ON favorites(user_id, saved_at DESC);
        CREATE TABLE progress (
            user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            film_id TEXT NOT NULL,
            episode_slug TEXT NOT NULL,
            episode_name TEXT NOT NULL,
            film_json TEXT NOT NULL,
            position REAL NOT NULL,
            duration REAL NOT NULL,
            updated_at INTEGER NOT NULL,
            PRIMARY KEY(user_id, film_id, episode_slug)
        );
        CREATE INDEX progress_updated ON progress(user_id, updated_at DESC);
    ";

    #[test]
    fn version_one_database_is_upgraded_and_scrubbed() {
        let dir = TempDir::new("upgrade");
        {
            // A database as the first release left it: the same tables, and a row removed
            // without being overwritten.
            let old = Connection::open(dir.0.join("accounts.db")).expect("open");
            old.pragma_update(None, "journal_mode", "WAL").expect("wal");
            old.pragma_update(None, "secure_delete", "OFF")
                .expect("pragma");
            old.execute_batch(&format!(
                "BEGIN; {LEGACY_V1_V2_SCHEMA} PRAGMA user_version = 1; COMMIT;
                 INSERT INTO users (username, password_phc, display_name, created_at)
                 VALUES ('Alice', 'phc', 'Alice', 1);
                 INSERT INTO progress VALUES
                 (1, 'film-kept-marker', 't', 't', '{{\"id\":\"film-kept-marker\"}}', 1.0, 9.0, 1);
                 INSERT INTO progress VALUES (1, 'film-gone-marker', 't', 't', '{{}}', 1.0, 9.0, 2);
                 DELETE FROM progress WHERE film_id = 'film-gone-marker';"
            ))
            .expect("old database");
        }
        assert!(on_disk(&dir.0, "film-gone-marker"));

        let store = AccountStore::open(&dir.0).expect("upgrade");

        assert!(!on_disk(&dir.0, "film-gone-marker"));
        assert_eq!(store.list_progress(1, None).expect("list").len(), 1);
        let record = store.find_user("alice").expect("find").expect("user");
        assert!(record.user.has_password);
        assert_eq!(record.user.discord, None);
        assert!(!record.user.has_rpc_token);
    }

    #[test]
    fn version_two_database_migrates_to_v3_preserving_users() {
        let dir = TempDir::new("upgrade-v2");
        {
            let old = Connection::open(dir.0.join("accounts.db")).expect("open");
            old.pragma_update(None, "journal_mode", "WAL").expect("wal");
            old.execute_batch(&format!(
                "BEGIN; {LEGACY_V1_V2_SCHEMA} PRAGMA user_version = 2; COMMIT;
                 INSERT INTO users (username, password_phc, display_name, created_at)
                 VALUES ('Ngoc', 'phc-hash', 'Ngọc', 100);"
            ))
            .expect("v2 database");
        }

        let store = AccountStore::open(&dir.0).expect("migrate v2");
        let record = store.find_user("ngoc").expect("find").expect("user");
        assert_eq!(record.user.username, "Ngoc");
        assert_eq!(record.user.display_name, "Ngọc");
        assert!(record.user.has_password);
        assert_eq!(record.user.discord, None);
        assert!(!record.user.has_rpc_token);
        assert_eq!(store.get_presence(record.user.id).expect("presence"), None);
    }

    #[test]
    fn discord_users_linking_rpc_token_and_presence_work() {
        let store = AccountStore::in_memory().expect("store");
        let profile_a = DiscordProfile {
            id: "123456789012345678".to_string(),
            username: "sourcetutmmo".to_string(),
            avatar: Some("https://cdn.discordapp.com/avatars/123456789012345678/abc.png?size=128".to_string()),
        };
        let user_a = store
            .create_discord_user("sourcetutmmo", "Source", &profile_a, 10)
            .expect("create discord user");
        assert_eq!(user_a.username, "sourcetutmmo");
        assert!(!user_a.has_password);
        assert_eq!(user_a.discord, Some(profile_a.clone()));

        // Duplicate preferred username deduplicates cleanly.
        let profile_b = DiscordProfile {
            id: "222222222222222222".to_string(),
            username: "sourcetutmmo".to_string(),
            avatar: None,
        };
        let user_b = store
            .create_discord_user("sourcetutmmo", "Second", &profile_b, 11)
            .expect("dedup discord user");
        assert_eq!(user_b.username, "sourcetutmmo_1");
        assert!(!user_b.has_password);
        assert_eq!(
            store
                .find_user_by_discord_id(&profile_a.id)
                .expect("find")
                .map(|u| u.id),
            Some(user_a.id)
        );

        // Link Discord to a password user, reject conflict when already owned by another user.
        let password_user = store
            .create_user("local_user", "phc", "Local", 12)
            .expect("local user");
        assert!(password_user.has_password);
        assert!(matches!(
            store.link_discord(password_user.id, &profile_a),
            Err(StoreError::Conflict)
        ));

        let profile_c = DiscordProfile {
            id: "333333333333333333".to_string(),
            username: "local_dc".to_string(),
            avatar: None,
        };
        let linked = store
            .link_discord(password_user.id, &profile_c)
            .expect("link")
            .expect("user");
        assert_eq!(linked.discord, Some(profile_c));

        let unlinked = store
            .unlink_discord(password_user.id)
            .expect("unlink")
            .expect("user");
        assert_eq!(unlinked.discord, None);

        // RPC token hash set/find/clear.
        let hash = [7_u8; 32];
        store
            .set_rpc_token_hash(user_a.id, Some(&hash))
            .expect("set rpc");
        let found = store
            .find_user_by_rpc_token(&hash)
            .expect("find rpc")
            .expect("user");
        assert_eq!(found.id, user_a.id);
        assert!(found.has_rpc_token);
        store.set_rpc_token_hash(user_a.id, None).expect("clear rpc");
        assert_eq!(store.find_user_by_rpc_token(&hash).expect("cleared"), None);

        // Presence upsert, get, overwrite, clear.
        let presence = WatchingPresence {
            film_id: "black-clover-2nd-season-a6073".to_string(),
            film_title: "Black Clover 2nd Season".to_string(),
            film_poster: "https://cdn1.lvn123.site/data/poster/bc.jpg".to_string(),
            episode_slug: "tap-01-115975".to_string(),
            episode_name: "Tập 01".to_string(),
            position: 312.5,
            duration: 1430.0,
            playing: true,
            updated_at: 1764000123,
        };
        store
            .upsert_presence(user_a.id, &presence)
            .expect("upsert presence");
        assert_eq!(
            store.get_presence(user_a.id).expect("get presence"),
            Some(presence.clone())
        );
        let paused = WatchingPresence {
            playing: false,
            position: 400.0,
            ..presence
        };
        store
            .upsert_presence(user_a.id, &paused)
            .expect("update presence");
        assert_eq!(
            store.get_presence(user_a.id).expect("get updated"),
            Some(paused)
        );
        store.clear_presence(user_a.id).expect("clear presence");
        assert_eq!(store.get_presence(user_a.id).expect("cleared"), None);
    }
}
