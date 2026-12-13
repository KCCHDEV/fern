use chrono::DateTime;
use fern_core::{create, devsync, google::{Auth, Google}, list, open, outbox, Item};
use std::{env, error::Error, fs, path::PathBuf, process::exit};

const KINDS: [&str; 5] = ["event", "task", "expense", "habit", "note"];
const USAGE: &str = "usage: fern add [--type event|task|expense|habit|note] [--start RFC3339] [--end RFC3339] [--all-day] [--amount N] <title>
       fern list
       fern login   sign in to Google in your browser
       fern sync    push queued changes to Google";

fn db_path() -> PathBuf {
    env::var_os("FERN_DB").map(PathBuf::from).unwrap_or_else(|| {
        dirs::data_dir().unwrap_or_else(|| ".".into()).join("fern").join("fern.sqlite")
    })
}

fn rfc3339(flag: &str, v: &str) -> Result<String, Box<dyn Error>> {
    DateTime::parse_from_rfc3339(v).map_err(|e| format!("{flag} must be RFC3339 like 2030-05-01T15:00:00+07:00: {e}"))?;
    Ok(v.into())
}

fn add(path: &PathBuf, mut args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let (mut kind, mut start, mut end, mut all_day, mut amount) = ("task".to_string(), None, None, false, None);
    // shortcut: flags must come before the title; M3 replaces this with the AI parser.
    while args.first().is_some_and(|a| a.starts_with("--")) {
        let flag = args.remove(0);
        if flag == "--all-day" {
            all_day = true;
            continue;
        }
        if args.is_empty() {
            return Err(USAGE.into());
        }
        let v = args.remove(0);
        match flag.as_str() {
            "--type" if KINDS.contains(&v.as_str()) => kind = v,
            "--start" => start = Some(rfc3339(&flag, &v)?),
            "--end" => end = Some(rfc3339(&flag, &v)?),
            "--amount" => amount = Some(v.parse::<f64>().map_err(|_| "--amount must be a number")?),
            _ => return Err(USAGE.into()),
        }
    }
    let title = args.join(" ");
    if title.trim().is_empty() {
        return Err(USAGE.into());
    }
    let mut item = Item::new(&kind, title.trim(), "cli");
    (item.start_at, item.end_at, item.all_day, item.amount) = (start, end, all_day, amount);
    create(&open(path)?, &item)?;
    println!("{}  {}", item.kind, item.title);
    Ok(())
}

fn sync(path: &PathBuf) -> Result<(), Box<dyn Error>> {
    let db = open(path)?;
    let mut google = Google::new(Auth::new()?, &db);
    // Other devices' changes first, so stale local pushes are dropped before they go out.
    let d = devsync::pull(&db, &mut google.http).map_err(|e| e.to_string())?;
    println!("devices: {} new, {} updated, {} conflicts", d.added, d.updated, d.conflicts);
    let r = outbox::process(&db, &mut google)?;
    println!("google: synced {}, will retry {}, failed {}", r.done, r.retried, r.failed);
    if let Some(e) = r.auth_error {
        return Err(e.into());
    }
    devsync::push(&db, &mut google.http).map_err(|e| e.to_string())?;
    Ok(())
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
            add(&path, args)?
        }
        Some("list") => {
            for i in list(&open(&path)?)? {
                let when = i.start_at.or(i.due_at).unwrap_or_default();
                println!("{:<8} {:<26} {}", i.kind, when, i.title);
            }
        }
        Some("login") => Auth::new()?.login()?,
        Some("sync") => sync(&path)?,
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
