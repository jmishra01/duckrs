//! `pintail-server`: serves PintailDB databases over the Postgres wire protocol.

use clap::{Parser, Subcommand};
use pintail_server::{Config, Server, config};
use std::io::BufRead;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "pintail-server",
    version,
    about = "PintailDB over the Postgres wire protocol"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serves the databases the configuration file describes.
    Serve {
        /// The configuration file (TOML).
        #[arg(long, short)]
        config: PathBuf,
    },
    /// Reads a password from standard input and prints the `[[users]]` entry that lets `name` log in with it.
    HashPassword {
        /// The user's name.
        name: String,
        /// The databases the user may open (default: all).
        #[arg(long = "database", short)]
        databases: Vec<String>,
    },
}

fn main() {
    let args = Args::parse();
    let result = match args.command {
        Command::Serve { config } => serve(&config),
        Command::HashPassword { name, databases } => hash_password(&name, databases),
    };
    if let Err(error) = result {
        eprintln!("pintail-server: {error}");
        std::process::exit(1);
    }
}

fn serve(path: &std::path::Path) -> Result<(), String> {
    let config = Config::load(path)?;
    if config.users.is_empty() {
        return Err(format!("{}: no [[users]], so nobody could log in", path.display()));
    }
    let tls = config.tls.is_some();
    // the certificate is read before the port is taken
    let server = Server::new(config.clone())?;
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(config.listen)
            .await
            .map_err(|error| format!("listening on {}: {error}", config.listen))?;
        let security = if !tls {
            "without TLS"
        } else if config.plaintext {
            "with TLS, or without it"
        } else {
            "with TLS"
        };
        eprintln!("pintail-server: listening on {}, {security}", config.listen);
        let http = match &config.http {
            Some(http) => {
                let listener = tokio::net::TcpListener::bind(http.listen)
                    .await
                    .map_err(|error| format!("listening on {} (http): {error}", http.listen))?;
                eprintln!(
                    "pintail-server: /healthz, /readyz and /metrics on http://{}",
                    http.listen
                );
                Some(listener)
            }
            None => None,
        };
        let operations = async {
            match http {
                Some(listener) => pintail_server::http::serve(server.clone(), listener).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            served = server.clone().serve(listener) => served.map_err(|error| error.to_string()),
            served = operations => served.map_err(|error| format!("http: {error}")),
            _ = tokio::signal::ctrl_c() => {
                eprintln!("pintail-server: stopping");
                Ok(())
            }
        }
    })
}

fn hash_password(name: &str, databases: Vec<String>) -> Result<(), String> {
    let mut password = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut password)
        .map_err(|error| error.to_string())?;
    let password = password.trim_end_matches(['\r', '\n']);
    if password.is_empty() {
        return Err("no password on standard input".to_string());
    }
    let (salt, salted) = pintail_server::hash_password(password);
    let databases = if databases.is_empty() {
        vec!["*".to_string()]
    } else {
        databases
    };
    let quoted: Vec<String> = databases.iter().map(|d| format!("{d:?}")).collect();
    println!("[[users]]");
    println!("name = {name:?}");
    println!("salt = \"{}\"", config::to_hex(&salt));
    println!("salted_password = \"{}\"", config::to_hex(&salted));
    println!("databases = [{}]", quoted.join(", "));
    Ok(())
}
