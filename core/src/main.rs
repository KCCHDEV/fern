use fern_core::{create, list, open, Item};
use std::{env, error::Error, fs, path::PathBuf, process::exit};

const KINDS: [&str; 5] = ["event", "task", "expense", "habit", "note"];
const USAGE: &str = "usage: fern add [--type event|task|expense|habit|note] <title>\n       fern list";

fn db_path() -> PathBuf {
    env::var_os("FERN_DB").map(PathBuf::from).unwrap_or_else(|| {
        dirs::data_dir().unwrap_or_else(|| ".".into()).join("fern").join("fern.sqlite")
    })
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    let path = db_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    match args.first().map(String::as_str) {
        Some("add") => {
            args.remove(0);
            let mut kind = "task".to_string();
            if args.first().map(String::as_str) == Some("--type") {
                if args.len() < 2 || !KINDS.contains(&args[1].as_str()) {
                    return Err(USAGE.into());
                }
                kind = args[1].clone();
                args.drain(..2);
            }
            let title = args.join(" ");
            if title.trim().is_empty() {
                return Err(USAGE.into());
            }
            let item = Item::new(&kind, title.trim(), "cli");
            create(&open(&path)?, &item)?;
            println!("{}  {}", item.kind, item.title);
        }
        Some("list") => {
            for i in list(&open(&path)?)? {
                let when = i.start_at.or(i.due_at).unwrap_or_default();
                println!("{:<8} {:<26} {}", i.kind, when, i.title);
            }
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        exit(1);
    }
}
