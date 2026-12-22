//! The man pages in `dist/man` are generated from the CLI definition and never edited by
//! hand. This test fails when they differ from what the definition gives now. To write them
//! anew: `CRABRANDR_UPDATE_MAN=1 cargo test -p crabrandr --test man_pages`.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use clap::CommandFactory;
use crabrandr::cli::Cli;

/// File name to content.
fn pages(dir: &Path) -> BTreeMap<String, String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read_to_string(&path).unwrap())
        })
        .collect()
}

fn generate(dir: &Path) {
    // A run that stopped half way may have left files behind.
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).unwrap();
    // `help` is clap's own command: `man` has no use for a page about it.
    let command = Cli::command().disable_help_subcommand(true);
    clap_mangen::generate_to(command, dir).unwrap();
}

#[test]
fn the_man_pages_match_the_cli_definition() {
    let committed = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dist/man");
    if std::env::var_os("CRABRANDR_UPDATE_MAN").is_some() {
        generate(&committed);
        return;
    }
    // Of this run alone: a second one in the same target directory writes its own.
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("man-{}", std::process::id()));
    generate(&dir);
    let (fresh, committed) = (pages(&dir), pages(&committed));
    fs::remove_dir_all(&dir).unwrap();
    let names = |pages: &BTreeMap<String, String>| pages.keys().cloned().collect::<Vec<_>>();
    let update = "run `CRABRANDR_UPDATE_MAN=1 cargo test -p crabrandr --test man_pages`";
    assert_eq!(
        names(&committed),
        names(&fresh),
        "dist/man has other pages than the CLI definition gives; {update}"
    );
    for (name, page) in &fresh {
        assert!(
            committed[name] == *page,
            "dist/man/{name} is stale; {update}"
        );
    }
}
