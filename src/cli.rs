use std::io::{self, Write};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::jellyfin::{auth, Client, FileStore, TokenStore};

#[derive(Debug, Parser)]
#[command(name = "trayplay", version, about = "Systray Jellyfin music player")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Authenticate against Jellyfin and store the access token
    Login {
        /// Server URL; falls back to `server` in config.toml
        #[arg(long)]
        server: Option<String>,
        /// Username; falls back to `username` in config.toml
        #[arg(long)]
        username: Option<String>,
    },
    /// Discard the stored access token
    Logout,
    /// Print a batch of random tracks; verifies auth and queries without the UI
    DumpRandom {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Print the user's playlists, or one playlist's entries with --id
    ///
    /// Temporary: the playlist endpoints were written from Jellyfin's docs, and
    /// this is what confirms them against a real server (including that
    /// PlaylistItemId comes back at all, which removal depends on). Remove once
    /// the UI exercises the same calls.
    DumpPlaylists {
        /// Playlist id; prints its entries instead of the list of playlists
        #[arg(long)]
        id: Option<String>,
    },
}

/// Runs a CLI subcommand on the given runtime. Returns Ok(()) when handled.
pub fn run(cmd: Command, cfg: &Config, rt: &tokio::runtime::Runtime) -> Result<()> {
    match cmd {
        Command::Login { server, username } => login(cfg, rt, server, username),
        Command::Logout => {
            FileStore::new()?.clear()?;
            println!("Stored credentials removed.");
            Ok(())
        }
        Command::DumpRandom { limit } => dump_random(rt, limit),
        Command::DumpPlaylists { id } => dump_playlists(rt, id),
    }
}

/// Client built from the stored token, which is what every read-only dump
/// subcommand needs and nothing else.
fn stored_client() -> Result<Client> {
    let creds = FileStore::new()?
        .load()?
        .context("no stored credentials, run `trayplay login` first")?;
    Client::authenticated(creds)
}

fn login(
    cfg: &Config,
    rt: &tokio::runtime::Runtime,
    server: Option<String>,
    username: Option<String>,
) -> Result<()> {
    let server = server
        .or_else(|| cfg.server.clone())
        .context("no server given; pass --server or set `server` in config.toml")?;
    let username = match username.or_else(|| cfg.username.clone()) {
        Some(u) => u,
        None => prompt("Username: ")?,
    };
    let password = auth::prompt_password(&username)?;

    let mut client = Client::new(&server)?;
    let creds = rt.block_on(client.login(&username, &password))?;

    let store = FileStore::new()?;
    store.store(&creds)?;

    println!(
        "Logged in as {} on {}. Token stored (mode 0600).",
        creds.username, creds.server
    );
    Ok(())
}

fn dump_random(rt: &tokio::runtime::Runtime, limit: u32) -> Result<()> {
    let client = stored_client()?;

    let tracks = rt.block_on(client.random_tracks(limit))?;
    println!("{} tracks", tracks.len());
    for t in &tracks {
        let secs = t.duration().map(|d| d.as_secs()).unwrap_or(0);
        println!(
            "{}  {:>3}:{:02}  {} - {} [{}]",
            t.id,
            secs / 60,
            secs % 60,
            t.display_artist(),
            t.name,
            t.album.as_deref().unwrap_or("-"),
        );
    }
    Ok(())
}

fn dump_playlists(rt: &tokio::runtime::Runtime, id: Option<String>) -> Result<()> {
    let client = stored_client()?;

    let Some(id) = id else {
        let playlists = rt.block_on(client.playlists())?;
        println!("{} playlists", playlists.len());
        for p in &playlists {
            // Three states, and the difference between the last two is the
            // point: "no" is the server refusing, "not reported" is the query
            // having failed to ask for the field at all.
            let can_delete = match p.can_delete {
                Some(true) => "yes",
                Some(false) => "no",
                None => "not reported",
            };
            println!(
                "{}  {:>4} entries  {}  [media_type={} can_delete={}]",
                p.id,
                p.child_count.unwrap_or(-1),
                p.name,
                p.media_type.as_deref().unwrap_or("-"),
                can_delete,
            );
        }
        return Ok(());
    };

    let tracks = rt.block_on(client.playlist_tracks(&id))?;
    println!("{} entries", tracks.len());
    for t in &tracks {
        // The entry id first: it is the whole reason this subcommand exists,
        // and an empty column means removal cannot work as designed.
        println!(
            "entry={}  item={}  {} - {}",
            t.playlist_item_id.as_deref().unwrap_or("MISSING"),
            t.id,
            t.display_artists(),
            t.name,
        );
    }
    Ok(())
}

fn prompt(label: &str) -> Result<String> {
    print!("{label}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_string())
}
