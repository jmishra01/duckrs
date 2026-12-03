//! The server's configuration: where it listens, where the databases live, and who may log in to which.

use serde::Deserialize;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// SCRAM-SHA-256 iterations of a stored password (PostgreSQL's default).
pub const SCRAM_ITERATIONS: usize = 4096;

/// What `pintail-server.toml` holds.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Address to listen on, as `host:port`.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// Directory of the database files: database `sales` is `<data_dir>/sales.db`. Without one, each database is in
    /// memory and gone when the server stops.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// Whether SQL may read and write files and URLs on the server (`enable_external_access`). Off by default: a
    /// client must not reach the server's files.
    #[serde(default)]
    pub external_access: bool,
    /// Who may log in.
    #[serde(default)]
    pub users: Vec<User>,
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 5433))
}

/// A user, with the SCRAM-SHA-256 salted password `pintail-server hash-password` prints. The server never sees the
/// password itself.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// The salt, in hex.
    pub salt: String,
    /// `SaltedPassword` of RFC 5802 (PBKDF2-HMAC-SHA-256 over the password and salt), in hex.
    pub salted_password: String,
    /// The databases the user may open; `"*"` is all of them.
    pub databases: Vec<String>,
}

impl User {
    pub fn may_open(&self, database: &str) -> bool {
        self.databases.iter().any(|allowed| allowed == "*" || allowed == database)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        let config: Config = toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
        config.check()?;
        Ok(config)
    }

    /// Checks what parsing can't: that user names are unique and their keys are hex.
    pub fn check(&self) -> Result<(), String> {
        for (index, user) in self.users.iter().enumerate() {
            if self.users[..index].iter().any(|other| other.name == user.name) {
                return Err(format!("user {:?} is listed twice", user.name));
            }
            for (field, value) in [("salt", &user.salt), ("salted_password", &user.salted_password)] {
                if from_hex(value).is_none() {
                    return Err(format!("user {:?}: {field} is not hex", user.name));
                }
            }
        }
        Ok(())
    }

    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.iter().find(|user| user.name == name)
    }
}

/// Whether `name` can be a database name: it becomes a file name, so it can't hold a path.
pub fn valid_database_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 63
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !name.starts_with('-')
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_names_hold_no_paths() {
        for name in ["sales", "a_b-1", "X"] {
            assert!(valid_database_name(name), "{name}");
        }
        for name in ["", "../etc", "a/b", "a.db", "-x", "a b", &"x".repeat(64)] {
            assert!(!valid_database_name(name), "{name}");
        }
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(from_hex(&to_hex(&[0, 1, 254, 255])), Some(vec![0, 1, 254, 255]));
        assert_eq!(from_hex("abc"), None);
        assert_eq!(from_hex("zz"), None);
    }

    #[test]
    fn config_parses_and_rejects_duplicates() {
        let text = r#"
            listen = "0.0.0.0:6000"
            [[users]]
            name = "alice"
            salt = "00ff"
            salted_password = "abcd"
            databases = ["sales"]
        "#;
        let config: Config = toml::from_str(text).unwrap();
        config.check().unwrap();
        assert_eq!(config.listen.port(), 6000);
        assert!(config.user("alice").unwrap().may_open("sales"));
        assert!(!config.user("alice").unwrap().may_open("hr"));
        assert!(!config.external_access);
        let twice = format!("{text}\n[[users]]\nname = \"alice\"\nsalt = \"00\"\nsalted_password = \"00\"\ndatabases = []");
        let config: Config = toml::from_str(&twice).unwrap();
        assert!(config.check().is_err());
    }
}
