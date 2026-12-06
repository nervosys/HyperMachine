//! `hm varstore`: an operator's commands for a guest's persistent variable
//! store, the file behind `VM::attach_varstore` (see
//! `hv2_core::devices::varstore` and docs/VARSTORE.md).
//!
//! Each works on a store no VM has open, taking the lock a VM takes, and
//! none creates one. Erasing and importing replace what a guest's firmware
//! kept, its Secure Boot variables among them, so both ask for `--yes`.
//! None of these is served to an agent: they exist here, on the host, only.

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand};
use hv2_core::devices::varstore;
use serde_json::json;

#[derive(Debug, Args)]
pub struct VarstoreArgs {
    #[command(subcommand)]
    pub command: VarstoreCommand,
}

#[derive(Debug, Subcommand)]
pub enum VarstoreCommand {
    /// Print a store's SHA-256 and how much of each half is still erased, as
    /// JSON
    Inspect {
        /// The store file
        store: PathBuf,
    },
    /// Copy a store to a new file, readable by you alone on Unix
    Export {
        /// The store file
        store: PathBuf,
        /// Where to write the copy; must not exist
        #[arg(long)]
        to: PathBuf,
    },
    /// Erase a store to 0xFF: every variable its guest kept is gone
    Erase {
        /// The store file
        store: PathBuf,
        /// Erase it; without this, say what would be erased and do nothing
        #[arg(long)]
        yes: bool,
    },
    /// Replace a store's contents with a 4 MiB file, such as an export
    Import {
        /// The store file
        store: PathBuf,
        /// The file to replace it with
        #[arg(long)]
        from: PathBuf,
        /// Replace it; without this, say what would be replaced and do
        /// nothing
        #[arg(long)]
        yes: bool,
    },
}

/// Exit code of a refused or unconfirmed command.
const REFUSED: i32 = 2;

/// Run one command; returns the process's exit code.
///
/// # Errors
///
/// None of its own: a refusal is printed and answered with exit code 2.
pub fn run(args: VarstoreArgs) -> Result<i32> {
    let outcome = match args.command {
        VarstoreCommand::Inspect { store } => {
            varstore::inspect(&store).map(|seen| serde_json::to_value(seen).unwrap_or_default())
        }
        VarstoreCommand::Export { store, to } => {
            varstore::export(&store, &to).map(|sha256| json!({ "exported": to, "sha256": sha256 }))
        }
        VarstoreCommand::Erase { store, yes } => {
            if !yes {
                return Ok(unconfirmed(&store, "erased to 0xFF"));
            }
            varstore::erase(&store).map(|sha256| json!({ "erased": store, "sha256": sha256 }))
        }
        VarstoreCommand::Import { store, from, yes } => {
            if !yes {
                return Ok(unconfirmed(
                    &store,
                    &format!("replaced by {}", from.display()),
                ));
            }
            varstore::import(&store, &from)
                .map(|sha256| json!({ "imported": from, "into": store, "sha256": sha256 }))
        }
    };
    match outcome {
        Ok(value) => {
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(0)
        }
        Err(e) => {
            eprintln!("hm varstore: {e}");
            Ok(REFUSED)
        }
    }
}

fn unconfirmed(store: &std::path::Path, what: &str) -> i32 {
    eprintln!(
        "hm varstore: {} would be {what}, losing every variable its guest kept there. \
         Run again with --yes to do it.",
        store.display()
    );
    REFUSED
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn erasing_or_importing_without_yes_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("varstore.img");
        drop(varstore::VarStore::open(&store).unwrap());
        std::fs::write(dir.path().join("other.img"), vec![0u8; 4 << 20]).unwrap();
        let before = varstore::inspect(&store).unwrap();

        let erase = VarstoreArgs {
            command: VarstoreCommand::Erase {
                store: store.clone(),
                yes: false,
            },
        };
        assert_eq!(run(erase).unwrap(), REFUSED);
        let import = VarstoreArgs {
            command: VarstoreCommand::Import {
                store: store.clone(),
                from: dir.path().join("other.img"),
                yes: false,
            },
        };
        assert_eq!(run(import).unwrap(), REFUSED);
        assert_eq!(varstore::inspect(&store).unwrap(), before);

        let import = VarstoreArgs {
            command: VarstoreCommand::Import {
                store: store.clone(),
                from: dir.path().join("other.img"),
                yes: true,
            },
        };
        assert_eq!(run(import).unwrap(), 0);
        assert_eq!(varstore::inspect(&store).unwrap().locked_half_erased, 0);
    }

    #[test]
    fn a_missing_store_is_refused_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("typo.img");
        let inspect = VarstoreArgs {
            command: VarstoreCommand::Inspect {
                store: store.clone(),
            },
        };
        assert_eq!(run(inspect).unwrap(), REFUSED);
        assert!(!store.exists());
    }
}
