use chrono::{DateTime, Utc};
use fern_core::parser::{self, AiConfig, OpenAiHttp};
use fern_core::outbox::Remote;
use fern_core::{create, devsync, eventkit::{self, EventKit}, google::{Auth, Google}, list, open, outbox, setting, set_setting, Item};
use std::io::{BufRead, Write};
use std::{env, error::Error, fs, path::PathBuf, process::exit};

const KINDS: [&str; 5] = ["event", "task", "expense", "habit", "note"];
const USAGE: &str = "usage: fern add [--yes] <text, e.g. \"พรุ่งนี้บ่ายสาม ประชุมลูกค้า 1 ชม.\">
       fern add --type event|task|expense|habit|note [--start RFC3339] [--end RFC3339] [--all-day] [--amount N] <title>
       fern config ai <endpoint> <model>   OpenAI-compatible server for smarter parsing (API key read from stdin, optional)
       fern config set <event_target|reminders_target|eventkit_calendar_id|eventkit_list_id> <value>
                event_target: google (default) or eventkit; reminders_target: eventkit pushes tasks to Apple Reminders
       fern list
       fern login   sign in to Google in your browser
       fern sync    sync devices and push queued changes (Google, Apple Calendar/Reminders)";

fn db_path() -> PathBuf {
    env::var_os("FERN_DB").map(PathBuf::from).unwrap_or_else(|| {
        dirs::data_dir().unwrap_or_else(|| ".".into()).join("fern").join("fern.sqlite")
    })
}

fn rfc3339(flag: &str, v: &str) -> Result<String, Box<dyn Error>> {
    DateTime::parse_from_rfc3339(v).map_err(|e| format!("{flag} must be RFC3339 like 2030-05-01T15:00:00+07:00: {e}"))?;
    Ok(v.into())
}

/// Free text: parse it; anything uncertain is shown and needs a "y" unless --yes.
fn add_text(path: &PathBuf, mut args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let yes = args.first().is_some_and(|a| a == "--yes");
    if yes {
        args.remove(0);
    }
    let text = args.join(" ");
    if text.trim().is_empty() {
        return Err(USAGE.into());
    }
    let db = open(path)?;
    let now = parser::bangkok(Utc::now());
    let out = match AiConfig::load(&db) {
        Some(cfg) => parser::parse(&text, now, Some((&mut OpenAiHttp(cfg.key.clone()), &cfg))),
        None => parser::parse::<OpenAiHttp>(&text, now, None),
    };
    let i = &out.item;
    println!("{}  {}  {}", i.kind, i.start_at.as_deref().or(i.due_at.as_deref()).unwrap_or("-"), i.title);
    if out.draft && !yes {
        println!("not sure: {}", out.notes.join("; "));
        print!("save? [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !answer.trim().eq_ignore_ascii_case("y") {
            println!("not saved");
            return Ok(());
        }
    }
    create(&db, i)?;
    println!("saved");
    Ok(())
}

fn add(path: &PathBuf, mut args: Vec<String>) -> Result<(), Box<dyn Error>> {
    if !args.first().is_some_and(|a| a.starts_with("--") && a != "--yes") {
        return add_text(path, args);
    }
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
    let mut google = match Auth::new() {
        Ok(a) => Some(Google::new(a, &db)),
        Err(e) => {
            eprintln!("google: skipped ({e})");
            None
        }
    };
    if let Some(g) = google.as_mut() {
        // Other devices' changes first, so stale local pushes are dropped before they go out.
        let d = devsync::pull(&db, &mut g.http).map_err(|e| e.to_string())?;
        println!("devices: {} new, {} updated, {} conflicts", d.added, d.updated, d.conflicts);
    }
    let mut helper = if cfg!(target_os = "macos") { eventkit::find_binary().map(|b| eventkit::spawn(&b)).transpose()? } else { None };
    let mut apple = helper.as_mut().map(|h| EventKit {
        http: &mut h.http,
        calendar_id: setting(&db, "eventkit_calendar_id").ok().flatten(),
        list_id: setting(&db, "eventkit_list_id").ok().flatten(),
    });
    let mut remotes: Vec<(&'static str, &mut dyn Remote)> = vec![];
    if let Some(g) = google.as_mut() {
        remotes.push(("google", g));
    }
    if let Some(a) = apple.as_mut() {
        remotes.push(("eventkit", a));
    }
    let r = outbox::process(&db, &mut outbox::Router(remotes))?;
    println!("pushed {}, will retry {}, failed {}", r.done, r.retried, r.failed);
    if let Some(e) = r.auth_error {
        return Err(e.into());
    }
    if let Some(g) = google.as_mut() {
        devsync::push(&db, &mut g.http).map_err(|e| e.to_string())?;
    }
    Ok(())
}

const CONFIG_KEYS: [&str; 4] = ["event_target", "reminders_target", "eventkit_calendar_id", "eventkit_list_id"];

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
        Some("config") if args.len() == 4 && args[1] == "ai" => {
            // the key is read from stdin so it never lands in shell history or the process list
            let mut key = String::new();
            std::io::stdin().lock().read_line(&mut key)?;
            let key = key.trim();
            AiConfig::save(&open(&path)?, &args[2], &args[3], (!key.is_empty()).then_some(key))?;
            println!("saved");
        }
        Some("config") if args.len() == 4 && args[1] == "set" && CONFIG_KEYS.contains(&args[2].as_str()) => {
            set_setting(&open(&path)?, &args[2], &args[3])?;
            println!("saved");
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
