//! Free text (Thai/English) -> item. Dates, times, durations and amounts are resolved by
//! deterministic code (LLMs are bad at date arithmetic); the LLM, if configured, supplies
//! the type, title and tags. Anything uncertain comes back as a draft for the user to confirm.

use crate::google::Http;
use crate::{set_setting, setting, Item};
use chrono::{DateTime, Datelike, Duration, FixedOffset, Months, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const KINDS: [&str; 5] = ["event", "task", "expense", "habit", "note"];

/// Asia/Bangkok has no DST, so a fixed offset is exact (no tz database needed).
pub fn bangkok(now: DateTime<Utc>) -> DateTime<FixedOffset> {
    now.with_timezone(&FixedOffset::east_opt(7 * 3600).unwrap())
}

#[derive(Debug, Default, PartialEq, Clone)]
pub struct Parsed {
    pub kind: String,
    pub title: String,
    pub date: Option<NaiveDate>,
    pub time: Option<NaiveTime>,
    pub duration_min: Option<u32>,
    pub amount: Option<f64>,
    pub currency: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Outcome {
    pub item: Item,
    /// True when the user should confirm before anything is written.
    pub draft: bool,
    pub notes: Vec<String>,
}

// ---------- deterministic resolver ----------

/// Owned capture groups, so callers can keep them after `work` changes.
struct Caps {
    groups: Vec<Option<String>>,
    names: Vec<(String, usize)>,
}

impl Caps {
    fn at(&self, i: usize) -> Option<&str> {
        self.groups.get(i)?.as_deref()
    }
    fn name(&self, n: &str) -> Option<&str> {
        self.at(self.names.iter().find(|(k, _)| k == n)?.1)
    }
}

impl std::ops::Index<usize> for Caps {
    type Output = str;
    fn index(&self, i: usize) -> &str {
        self.at(i).unwrap_or("")
    }
}

/// Finds the first match, blanks it out of `work` (so later patterns cannot reuse it), returns the groups.
fn grab(work: &mut String, pattern: &str) -> Option<Caps> {
    let re = Regex::new(pattern).unwrap();
    let c = re.captures(work)?;
    let caps = Caps {
        groups: c.iter().map(|m| m.map(|m| m.as_str().to_string())).collect(),
        names: re.capture_names().enumerate().filter_map(|(i, n)| Some((n?.to_string(), i))).collect(),
    };
    let r = c.get(0)?.range();
    work.replace_range(r, " ");
    Some(caps)
}

fn num(s: &str) -> Option<u32> {
    s.parse().ok().or(match s {
        "หนึ่ง" => Some(1),
        "สอง" => Some(2),
        "สาม" => Some(3),
        "สี่" => Some(4),
        "ห้า" => Some(5),
        "หก" => Some(6),
        "เจ็ด" => Some(7),
        "แปด" => Some(8),
        "เก้า" => Some(9),
        "สิบ" => Some(10),
        "สิบเอ็ด" => Some(11),
        "สิบสอง" => Some(12),
        _ => None,
    })
}

const N: &str = r"(?P<n>\d{1,2}|สิบเอ็ด|สิบสอง|หนึ่ง|สอง|สาม|สี่|ห้า|หก|เจ็ด|แปด|เก้า|สิบ)";
const HALF: &str = r"(?P<h>ครึ่ง)?";

fn grab_time(work: &mut String) -> Option<NaiveTime> {
    let hm = |h: u32, m: u32| NaiveTime::from_hms_opt(h, m, 0);
    if let Some(c) = grab(work, r"(\d{1,2})[:.](\d{2})\s*(?:น\.?)?") {
        return hm(c[1].parse().ok()?, c[2].parse().ok()?);
    }
    if let Some(c) = grab(work, r"(?i)(\d{1,2})(?::(\d{2}))?\s*(am|pm)\b") {
        let h: u32 = c[1].parse().ok()?;
        let m: u32 = c.at(2).map_or(0, |m| m.parse().unwrap_or(0));
        return hm(h % 12 + if c[3].eq_ignore_ascii_case("pm") { 12 } else { 0 }, m);
    }
    if grab(work, "เที่ยงคืน").is_some() {
        return hm(0, 0);
    }
    if let Some(c) = grab(work, &format!("เที่ยง{HALF}")) {
        return hm(12, if c.name("h").is_some() { 30 } else { 0 });
    }
    if let Some(c) = grab(work, &format!("บ่าย\\s*โมง{HALF}")) {
        return hm(13, if c.name("h").is_some() { 30 } else { 0 });
    }
    // (pattern, hour from the spoken number); the Thai clock counts differently per period
    type Hour = fn(u32) -> Option<u32>;
    let table: [(String, Hour); 8] = [
        (format!("ตี\\s*{N}{HALF}"), |n| (1..=5).contains(&n).then_some(n)),
        (format!("{N}\\s*ทุ่ม{HALF}"), |n| (1..=5).contains(&n).then_some(n + 18)),
        (format!("บ่าย\\s*{N}(?:\\s*โมง)?{HALF}"), |n| (1..=6).contains(&n).then_some(n + 12)),
        (format!("เย็น\\s*{N}(?:\\s*โมง)?{HALF}"), |n| (3..=8).contains(&n).then_some(n + 12)),
        (format!("เช้า\\s*{N}(?:\\s*โมง)?{HALF}"), |n| (5..=11).contains(&n).then_some(n)),
        (format!("{N}\\s*โมง\\s*เย็น{HALF}"), |n| (3..=8).contains(&n).then_some(n + 12)),
        (format!("{N}\\s*โมง\\s*เช้า{HALF}"), |n| (5..=11).contains(&n).then_some(n)),
        // bare "N โมง" is only unambiguous in the morning (7-11)
        (format!("{N}\\s*โมง{HALF}"), |n| (7..=11).contains(&n).then_some(n)),
    ];
    for (pat, hour) in table {
        let mut probe = work.clone();
        if let Some(c) = grab(&mut probe, &pat) {
            if let Some(h) = num(c.name("n")?).and_then(hour) {
                *work = probe;
                return hm(h, if c.name("h").is_some() { 30 } else { 0 });
            }
        }
    }
    let c = grab(work, r"(\d{1,2})\s*นาฬิกา")?;
    hm(c[1].parse().ok()?, 0)
}

fn weekday_date(today: NaiveDate, wd: Weekday, next_week: bool) -> NaiveDate {
    let (t, w) = (today.weekday().num_days_from_monday() as i64, wd.num_days_from_monday() as i64);
    if next_week {
        today - Duration::days(t) + Duration::days(7 + w) // that weekday in the following Mon-Sun week
    } else {
        today + Duration::days((w + 7 - t) % 7) // today counts
    }
}

fn weekday(name: &str) -> Option<Weekday> {
    Some(match name.to_lowercase().as_str() {
        "จันทร์" | "monday" => Weekday::Mon,
        "อังคาร" | "tuesday" => Weekday::Tue,
        "พุธ" | "wednesday" => Weekday::Wed,
        "พฤหัสบดี" | "พฤหัส" | "thursday" => Weekday::Thu,
        "ศุกร์" | "friday" => Weekday::Fri,
        "เสาร์" | "saturday" => Weekday::Sat,
        "อาทิตย์" | "sunday" => Weekday::Sun,
        _ => return None,
    })
}

fn grab_date(work: &mut String, today: NaiveDate) -> Option<NaiveDate> {
    let day = |n: i64| Some(today + Duration::days(n));
    if grab(work, "วันนี้|(?i)\\btoday\\b").is_some() {
        return day(0);
    }
    if grab(work, "มะรืน(?:นี้)?|(?i)day after tomorrow").is_some() {
        return day(2);
    }
    if grab(work, "พรุ่งนี้|(?i)\\b(?:tomorrow|tmr)\\b").is_some() {
        return day(1);
    }
    if let Some(c) = grab(work, "อีก\\s*(\\d+)\\s*วัน|(?i)\\bin\\s+(\\d+)\\s+days?\\b") {
        return day(c.at(1).or(c.at(2))?.parse().ok()?);
    }
    // Sunday needs the "วัน" prefix: bare "อาทิตย์หน้า" means "next week"
    let next = |c: &Caps| c.name("nx") == Some("หน้า");
    if let Some(c) = grab(work, "วัน(?P<w>อาทิตย์)\\s*(?P<nx>หน้า|นี้)?") {
        return Some(weekday_date(today, weekday(c.name("w")?)?, next(&c)));
    }
    if let Some(c) = grab(work, "(?:วัน)?(?P<w>จันทร์|อังคาร|พุธ|พฤหัสบดี|พฤหัส|ศุกร์|เสาร์)\\s*(?P<nx>หน้า|นี้)?") {
        return Some(weekday_date(today, weekday(c.name("w")?)?, next(&c)));
    }
    if let Some(c) = grab(work, "(?i)\\b(?P<nx>next\\s+)?(?P<w2>monday|tuesday|wednesday|thursday|friday|saturday|sunday)\\b") {
        return Some(weekday_date(today, weekday(c.name("w2")?)?, c.name("nx").is_some()));
    }
    if grab(work, "(?:อาทิตย์|สัปดาห์)\\s*หน้า|(?i)next week").is_some() {
        return day(7);
    }
    if grab(work, "เดือนหน้า|(?i)next month").is_some() {
        return today.checked_add_months(Months::new(1));
    }
    let c = grab(work, "(\\d{1,2})/(\\d{1,2})(?:/(\\d{2,4}))?")?; // day/month[/year], the Thai order
    let (d, m): (u32, u32) = (c[1].parse().ok()?, c[2].parse().ok()?);
    if let Some(y) = c.at(3) {
        let y: i32 = y.parse().ok()?;
        return NaiveDate::from_ymd_opt(if y > 2400 { y - 543 } else if y < 100 { 2000 + y } else { y }, m, d);
    }
    let this_year = NaiveDate::from_ymd_opt(today.year(), m, d)?;
    if this_year >= today { Some(this_year) } else { NaiveDate::from_ymd_opt(today.year() + 1, m, d) }
}

fn grab_duration(work: &mut String) -> Option<u32> {
    if grab(work, "ครึ่ง\\s*ชั่วโมง|ครึ่ง\\s*ชม\\.?").is_some() {
        return Some(30);
    }
    if let Some(c) = grab(work, "(?i)(\\d+(?:\\.\\d+)?)\\s*(?:ชม\\.?|ชั่วโมง|hours?|hrs?)") {
        return Some((c[1].parse::<f64>().ok()? * 60.0).round() as u32);
    }
    grab(work, "(?i)(\\d+)\\s*(?:นาที|mins?|minutes?)").and_then(|c| c[1].parse().ok())
}

fn grab_amount(work: &mut String) -> Option<(f64, String)> {
    let n = "(\\d[\\d,]*(?:\\.\\d+)?)";
    let money = |s: &str| s.replace(',', "").parse::<f64>().ok();
    if let Some(c) = grab(work, &format!("(?i)(฿|\\$)\\s*{n}")) {
        return Some((money(&c[2])?, if &c[1] == "$" { "USD" } else { "THB" }.into()));
    }
    let c = grab(work, &format!("(?i){n}\\s*(บาท|฿|thb|baht|usd|\\$|dollars?)"))?;
    let cur = if matches!(c[2].to_lowercase().as_str(), "usd" | "$" | "dollar" | "dollars") { "USD" } else { "THB" };
    Some((money(&c[1])?, cur.into()))
}

/// What the deterministic rules can tell from `text`; `rest` is the text left over (the title).
#[derive(Debug, Default, PartialEq)]
pub struct Found {
    pub date: Option<NaiveDate>,
    pub time: Option<NaiveTime>,
    pub duration_min: Option<u32>,
    pub amount: Option<(f64, String)>,
    pub rest: String,
}

pub fn resolve(text: &str, now: DateTime<FixedOffset>) -> Found {
    let mut work = text.to_string();
    // amounts and durations first, so "45.50 บาท" or "1.5 ชม." are not mistaken for times
    let amount = grab_amount(&mut work);
    let duration_min = grab_duration(&mut work);
    let date = grab_date(&mut work, now.date_naive());
    let time = grab_time(&mut work);
    Found { date, time, duration_min, amount, rest: work.split_whitespace().collect::<Vec<_>>().join(" ") }
}

// ---------- parsing ----------

/// No-LLM fallback: good enough that the app works out of the box.
pub fn heuristic(text: &str, now: DateTime<FixedOffset>) -> Parsed {
    let f = resolve(text, now);
    let kind = match (&f.amount, &f.date, &f.time) {
        (Some(_), ..) => "expense",
        (None, Some(_), Some(_)) => "event",
        _ => "task",
    };
    let title = if f.rest.is_empty() { text.trim().to_string() } else { f.rest };
    Parsed {
        kind: kind.into(),
        title,
        date: f.date,
        time: f.time,
        duration_min: f.duration_min,
        currency: f.amount.as_ref().map(|a| a.1.clone()),
        amount: f.amount.map(|a| a.0),
        tags: vec![],
    }
}

#[derive(Deserialize, Default)]
struct Llm {
    #[serde(rename = "type")]
    kind: Option<String>,
    title: Option<String>,
    date: Option<String>,
    time: Option<String>,
    duration_min: Option<u32>,
    amount: Option<f64>,
    currency: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    confidence: Option<f64>,
}

pub struct AiConfig {
    pub endpoint: String,
    pub model: String,
    pub key: Option<String>,
}

const KEYCHAIN_USER: &str = "ai-api-key";

impl AiConfig {
    /// None until the user sets an endpoint; any OpenAI-compatible server works (Ollama, llama.cpp, a cloud API).
    pub fn load(conn: &Connection) -> Option<AiConfig> {
        let endpoint = setting(conn, "ai_endpoint").ok()??;
        let model = setting(conn, "ai_model").ok()??;
        let key = keyring::Entry::new("fern", KEYCHAIN_USER).and_then(|e| e.get_password()).ok();
        Some(AiConfig { endpoint, model, key })
    }
    pub fn save(conn: &Connection, endpoint: &str, model: &str, key: Option<&str>) -> Result<(), String> {
        set_setting(conn, "ai_endpoint", endpoint.trim_end_matches('/')).map_err(|e| e.to_string())?;
        set_setting(conn, "ai_model", model).map_err(|e| e.to_string())?;
        if let Some(k) = key {
            keyring::Entry::new("fern", KEYCHAIN_USER).and_then(|e| e.set_password(k)).map_err(|e| format!("keychain: {e}"))?;
        }
        Ok(())
    }
}

/// Bearer-key HTTP for the OpenAI-compatible endpoint (same trait as the Google clients, so tests can fake it).
pub struct OpenAiHttp(pub Option<String>);

impl Http for OpenAiHttp {
    fn request(&mut self, method: &str, url: &str, body: Option<&Value>) -> Result<(u16, Value), crate::outbox::Failure> {
        let mut req = ureq::request(method, url).timeout(std::time::Duration::from_secs(60));
        if let Some(k) = &self.0 {
            req = req.set("Authorization", &format!("Bearer {k}"));
        }
        match req.send_json(body.cloned().unwrap_or(Value::Null)) {
            Ok(r) => Ok((r.status(), r.into_json().unwrap_or(Value::Null))),
            Err(ureq::Error::Status(c, r)) => Ok((c, r.into_json().unwrap_or(Value::Null))),
            Err(e) => Err(crate::outbox::Failure::Retry(e.to_string())),
        }
    }
}

fn prompt(now: DateTime<FixedOffset>) -> String {
    format!(
        "You turn one line of a personal note (Thai or English) into JSON. Reply with JSON only: \
         {{\"type\": \"event|task|expense|habit|note\", \"title\": string, \"date\": \"YYYY-MM-DD\"|null, \
         \"time\": \"HH:MM\"|null, \"duration_min\": int|null, \"amount\": number|null, \"currency\": string|null, \
         \"tags\": [string], \"confidence\": number 0..1}}. The title is the short subject only: no date, time or \
         amount in it. Current time in Bangkok: {}, {}.",
        now.to_rfc3339(),
        now.weekday()
    )
}

fn json_in(content: &str) -> Option<Llm> {
    let t = content.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    serde_json::from_str(t).ok()
}

fn ask<H: Http>(llm: &mut H, cfg: &AiConfig, text: &str, now: DateTime<FixedOffset>) -> Result<Llm, String> {
    let body = json!({
        "model": cfg.model, "temperature": 0,
        "response_format": { "type": "json_object" },
        "messages": [{ "role": "system", "content": prompt(now) }, { "role": "user", "content": text }],
    });
    let (status, reply) = llm.request("POST", &format!("{}/chat/completions", cfg.endpoint), Some(&body)).map_err(|e| e.to_string())?;
    if status != 200 {
        return Err(format!("AI endpoint answered HTTP {status}"));
    }
    json_in(reply["choices"][0]["message"]["content"].as_str().unwrap_or("")).ok_or_else(|| "AI reply was not valid JSON".into())
}

const MIN_CONFIDENCE: f64 = 0.7;

pub fn parse<H: Http>(text: &str, now: DateTime<FixedOffset>, llm: Option<(&mut H, &AiConfig)>) -> Outcome {
    let found = resolve(text, now);
    let base = heuristic(text, now);
    let mut notes = vec![];
    let mut p = base.clone();
    if let Some((http, cfg)) = llm {
        match ask(http, cfg, text, now) {
            Ok(l) => {
                match l.kind.as_deref() {
                    Some(k) if KINDS.contains(&k) => p.kind = k.into(),
                    _ => notes.push("AI gave no valid type".into()),
                }
                if let Some(t) = l.title.filter(|t| !t.trim().is_empty()) {
                    p.title = t.trim().into();
                }
                p.tags = l.tags;
                // Deterministic values beat the LLM's; the LLM only fills what the rules could not find.
                p.date = found.date.or_else(|| l.date.as_deref().and_then(|d| d.parse().ok()));
                p.time = found.time.or_else(|| l.time.as_deref().and_then(|t| NaiveTime::parse_from_str(t, "%H:%M").ok()));
                p.duration_min = found.duration_min.or(l.duration_min);
                if found.amount.is_none() {
                    (p.amount, p.currency) = (l.amount, l.currency);
                }
                if l.confidence.unwrap_or(0.0) < MIN_CONFIDENCE {
                    notes.push("AI is not confident".into());
                }
            }
            Err(e) => notes.push(format!("{e}; used simple rules")),
        }
    }
    if p.kind == "event" && p.date.is_none() {
        notes.push("event without a date".into());
    }
    if p.kind == "expense" && p.amount.is_none() {
        notes.push("expense without an amount".into());
    }
    let draft = !notes.is_empty();
    Outcome { item: to_item(&p, "parser"), draft, notes }
}

pub fn to_item(p: &Parsed, origin: &str) -> Item {
    let mut i = Item::new(&p.kind, &p.title, origin);
    let at = |d: NaiveDate, t: NaiveTime| {
        FixedOffset::east_opt(7 * 3600).unwrap().from_local_datetime(&d.and_time(t)).single().map(|d| d.to_rfc3339())
    };
    let midnight = NaiveTime::MIN;
    match (p.kind.as_str(), p.date) {
        ("event", Some(d)) => {
            i.all_day = p.time.is_none();
            i.start_at = at(d, p.time.unwrap_or(midnight));
            if let Some(t) = p.time {
                let start = d.and_time(t) + Duration::minutes(p.duration_min.unwrap_or(60) as i64);
                i.end_at = at(start.date(), start.time());
            }
        }
        ("task", Some(d)) => i.due_at = at(d, p.time.unwrap_or(midnight)),
        ("expense" | "habit", Some(d)) => i.start_at = at(d, p.time.unwrap_or(midnight)),
        _ => {}
    }
    (i.amount, i.currency) = (p.amount, p.currency.clone());
    if !p.tags.is_empty() {
        i.tags = serde_json::to_string(&p.tags).ok();
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wednesday 2030-05-01 10:00 in Bangkok.
    fn now() -> DateTime<FixedOffset> {
        bangkok(Utc.with_ymd_and_hms(2030, 5, 1, 3, 0, 0).unwrap())
    }
    fn d(y: i32, m: u32, day: u32) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(y, m, day)
    }
    fn date(text: &str) -> Option<NaiveDate> {
        resolve(text, now()).date
    }
    fn time(text: &str) -> Option<String> {
        resolve(text, now()).time.map(|t| t.format("%H:%M").to_string())
    }

    #[test]
    fn the_test_clock_is_a_wednesday() {
        assert_eq!(now().weekday(), Weekday::Wed);
    }

    #[test]
    fn thai_relative_dates() {
        assert_eq!(date("วันนี้"), d(2030, 5, 1));
        assert_eq!(date("พรุ่งนี้ประชุม"), d(2030, 5, 2));
        assert_eq!(date("มะรืนนี้"), d(2030, 5, 3));
        assert_eq!(date("อีก 3 วัน"), d(2030, 5, 4));
        assert_eq!(date("ศุกร์"), d(2030, 5, 3)); // coming Friday
        assert_eq!(date("วันศุกร์นี้"), d(2030, 5, 3));
        assert_eq!(date("ศุกร์หน้า"), d(2030, 5, 10)); // Friday of next week
        assert_eq!(date("วันพุธ"), d(2030, 5, 1)); // today counts
        assert_eq!(date("พุธหน้า"), d(2030, 5, 8));
        assert_eq!(date("วันอาทิตย์"), d(2030, 5, 5));
        assert_eq!(date("อาทิตย์หน้า"), d(2030, 5, 8)); // a week, not Sunday
        assert_eq!(date("เดือนหน้า"), d(2030, 6, 1));
        assert_eq!(date("15/3"), d(2031, 3, 15)); // already past this year
        assert_eq!(date("15/5"), d(2030, 5, 15));
        assert_eq!(date("2/1/2573"), d(2030, 1, 2)); // Buddhist year
    }

    #[test]
    fn english_dates() {
        assert_eq!(date("meet tomorrow"), d(2030, 5, 2));
        assert_eq!(date("lunch next friday"), d(2030, 5, 10));
        assert_eq!(date("friday standup"), d(2030, 5, 3));
        assert_eq!(date("in 2 days"), d(2030, 5, 3));
    }

    #[test]
    fn thai_clock_times() {
        assert_eq!(time("บ่ายสาม").as_deref(), Some("15:00"));
        assert_eq!(time("บ่ายสามครึ่ง").as_deref(), Some("15:30"));
        assert_eq!(time("บ่ายสามโมง").as_deref(), Some("15:00"));
        assert_eq!(time("บ่ายโมง").as_deref(), Some("13:00"));
        assert_eq!(time("บ่าย 2").as_deref(), Some("14:00"));
        assert_eq!(time("สามทุ่ม").as_deref(), Some("21:00"));
        assert_eq!(time("สองทุ่มครึ่ง").as_deref(), Some("20:30"));
        assert_eq!(time("ตีสอง").as_deref(), Some("02:00"));
        assert_eq!(time("เที่ยง").as_deref(), Some("12:00"));
        assert_eq!(time("เที่ยงคืน").as_deref(), Some("00:00"));
        assert_eq!(time("เช้าเก้าโมง").as_deref(), Some("09:00"));
        assert_eq!(time("สิบโมง").as_deref(), Some("10:00"));
        assert_eq!(time("สิบเอ็ดโมง").as_deref(), Some("11:00"));
        assert_eq!(time("สี่โมงเย็น").as_deref(), Some("16:00"));
        assert_eq!(time("หกโมงเช้า").as_deref(), Some("06:00"));
        assert_eq!(time("15:30").as_deref(), Some("15:30"));
        assert_eq!(time("10.30 น.").as_deref(), Some("10:30"));
        assert_eq!(time("3pm").as_deref(), Some("15:00"));
        assert_eq!(time("9:15 am").as_deref(), Some("09:15"));
        assert_eq!(time("สามโมง"), None); // ambiguous: left to the AI / confirmation
        assert_eq!(time("ซื้อนม"), None);
    }

    #[test]
    fn durations_and_amounts_are_not_mistaken_for_times() {
        let f = resolve("กาแฟ 45.50 บาท", now());
        assert_eq!((f.amount, f.time), (Some((45.5, "THB".into())), None));
        assert_eq!(resolve("ประชุม 1.5 ชม.", now()).duration_min, Some(90));
        assert_eq!(resolve("โทร 30 นาที", now()).duration_min, Some(30));
        assert_eq!(resolve("งาน ครึ่งชั่วโมง", now()).duration_min, Some(30));
        assert_eq!(resolve("lunch $12", now()).amount, Some((12.0, "USD".into())));
        assert_eq!(resolve("เช่า 12,000 บาท", now()).amount, Some((12000.0, "THB".into())));
    }

    #[test]
    fn the_brief_example_without_an_llm() {
        let out = parse::<OpenAiHttp>("พรุ่งนี้บ่ายสาม ประชุมลูกค้า 1 ชม.", now(), None);
        let i = out.item;
        assert!(!out.draft);
        assert_eq!((i.kind.as_str(), i.title.as_str()), ("event", "ประชุมลูกค้า"));
        assert_eq!(i.start_at.as_deref(), Some("2030-05-02T15:00:00+07:00"));
        assert_eq!(i.end_at.as_deref(), Some("2030-05-02T16:00:00+07:00"));
    }

    #[test]
    fn heuristic_types() {
        let t = |s: &str| heuristic(s, now()).kind;
        assert_eq!(t("กาแฟ 45 บาท"), "expense");
        assert_eq!(t("พรุ่งนี้ซื้อนม"), "task");
        assert_eq!(t("ซื้อนม"), "task");
        let i = to_item(&heuristic("พรุ่งนี้ซื้อนม", now()), "t");
        assert_eq!(i.due_at.as_deref(), Some("2030-05-02T00:00:00+07:00"));
    }

    #[test]
    fn event_across_midnight_and_all_day() {
        let i = to_item(&heuristic("พรุ่งนี้สามทุ่มครึ่ง ดูหนัง 3 ชม. ประชุม", now()), "t");
        assert_eq!(i.end_at.as_deref(), Some("2030-05-03T00:30:00+07:00"));
        let p = Parsed { kind: "event".into(), title: "trip".into(), date: d(2030, 5, 9), ..Default::default() };
        let i = to_item(&p, "t");
        assert!(i.all_day && i.end_at.is_none());
    }

    // ----- with a (fake) LLM -----

    struct Fake(Vec<Value>);
    impl Http for Fake {
        fn request(&mut self, _: &str, _: &str, _: Option<&Value>) -> Result<(u16, Value), crate::outbox::Failure> {
            Ok((200, json!({ "choices": [{ "message": { "content": self.0.remove(0).to_string() } }] })))
        }
    }
    fn cfg() -> AiConfig {
        AiConfig { endpoint: "http://x".into(), model: "m".into(), key: None }
    }
    fn run(text: &str, reply: Value) -> Outcome {
        parse(text, now(), Some((&mut Fake(vec![reply]), &cfg())))
    }

    #[test]
    fn llm_supplies_type_title_and_tags_rules_supply_dates() {
        let o = run(
            "พรุ่งนี้บ่ายสาม ประชุมลูกค้า",
            json!({"type": "event", "title": "ประชุมลูกค้า", "date": "2030-12-25", "time": "09:00", "tags": ["work"], "confidence": 0.95}),
        );
        assert!(!o.draft);
        // the LLM's wrong date/time lose to the deterministic ones
        assert_eq!(o.item.start_at.as_deref(), Some("2030-05-02T15:00:00+07:00"));
        assert_eq!(o.item.tags.as_deref(), Some("[\"work\"]"));
    }

    #[test]
    fn llm_fills_in_what_rules_could_not_find() {
        let o = run("dentist on the 9th of May at half past two", json!({"type": "event", "title": "Dentist", "date": "2030-05-09", "time": "14:30", "confidence": 0.9}));
        assert_eq!(o.item.start_at.as_deref(), Some("2030-05-09T14:30:00+07:00"));
    }

    #[test]
    fn low_confidence_or_bad_output_becomes_a_draft() {
        assert!(run("ซื้อนม", json!({"type": "task", "title": "ซื้อนม", "confidence": 0.3})).draft);
        assert!(run("ซื้อนม", json!({"type": "banana", "title": "x", "confidence": 0.9})).draft);
        let o = parse("ซื้อนม", now(), Some((&mut Fake(vec![Value::String("not json".into())]), &cfg())));
        assert!(o.draft);
        assert_eq!(o.item.title, "ซื้อนม"); // fell back to the simple rules
    }

    #[test]
    fn fenced_json_is_accepted() {
        assert!(json_in("```json\n{\"type\":\"task\",\"title\":\"a\"}\n```").is_some());
    }
}
