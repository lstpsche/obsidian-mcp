//! Resolve periodic notes and expand their templates.
//!
//! Rust callers pass a [`jiff::civil::Date`] for a calendar day. File and
//! source status timestamps use [`jiff::Timestamp`] for instants in UTC.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use super::fs::VaultRoot;
use super::path::{VaultPath, logical_join};
use jiff::ZonedDateTime;
use jiff::civil::{Date, ISOWeekDate, Weekday};
use jiff::fmt::strtime::{self, BrokenDownTime};
use regex::Regex;
use serde::Deserialize;

use crate::error::{VaultError, VaultResult};
use crate::models::{NotePeriod, PeriodicNoteConfig};

// ── Internal deserialization types ─────────────────────────────────────

/// Core daily notes config: `.obsidian/daily-notes.json`
#[derive(Deserialize)]
struct CoreDailyNotesConfig {
    format: Option<String>,
    folder: Option<String>,
    template: Option<String>,
}

/// A single period entry in the Periodic Notes plugin config.
#[derive(Deserialize)]
struct PluginPeriodEntry {
    enabled: Option<bool>,
    format: Option<String>,
    folder: Option<String>,
    #[serde(alias = "templatePath")]
    template: Option<String>,
}

/// Periodic Notes community plugin config.
/// Supports the newer CalendarSet format and the legacy flat format.
#[derive(Deserialize)]
#[serde(untagged)]
enum PluginPeriodicConfig {
    CalendarSets {
        #[serde(rename = "calendarSets")]
        calendar_sets: Vec<CalendarSet>,
    },
    Legacy(Box<LegacyPluginConfig>),
}

#[derive(Deserialize)]
struct CalendarSet {
    day: Option<PluginPeriodEntry>,
    week: Option<PluginPeriodEntry>,
    month: Option<PluginPeriodEntry>,
    quarter: Option<PluginPeriodEntry>,
    year: Option<PluginPeriodEntry>,
}

#[derive(Deserialize)]
struct LegacyPluginConfig {
    #[serde(alias = "day")]
    daily: Option<PluginPeriodEntry>,
    #[serde(alias = "week")]
    weekly: Option<PluginPeriodEntry>,
    #[serde(alias = "month")]
    monthly: Option<PluginPeriodEntry>,
    #[serde(alias = "quarter")]
    quarterly: Option<PluginPeriodEntry>,
    #[serde(alias = "year")]
    yearly: Option<PluginPeriodEntry>,
}

// ── Default formats ────────────────────────────────────────────────────

fn default_format(period: &NotePeriod) -> &'static str {
    match period {
        NotePeriod::Daily => "YYYY-MM-DD",
        NotePeriod::Weekly => "gggg-[W]ww",
        NotePeriod::Monthly => "YYYY-MM",
        NotePeriod::Quarterly => "YYYY-[Q]Q",
        NotePeriod::Yearly => "YYYY",
    }
}

fn default_config(period: &NotePeriod) -> PeriodicNoteConfig {
    PeriodicNoteConfig {
        format: default_format(period).to_string(),
        folder: None,
        template: None,
    }
}

// ── Moment.js → strftime format conversion ───────────────────────────────

/// Token mapping table. **Must** be sorted by token length descending so the
/// scanner picks the longest match first (e.g. `MMMM` before `MM`).
const TOKEN_MAP: &[(&str, &str)] = &[
    // 4-char
    ("GGGG", "%G"),
    ("MMMM", "%B"),
    ("YYYY", "%Y"),
    ("dddd", "%A"),
    ("gggg", "%G"),
    // 3-char
    ("MMM", "%b"),
    ("ddd", "%a"),
    // 2-char
    ("DD", "%d"),
    ("Do", "%-d"),
    ("GG", "%G"),
    ("HH", "%H"),
    ("MM", "%m"),
    ("WW", "%V"),
    ("YY", "%y"),
    ("ZZ", "%z"),
    ("dd", "%a"),
    ("gg", "%G"),
    ("hh", "%I"),
    ("mm", "%M"),
    ("ss", "%S"),
    ("ww", "%V"),
    // 1-char
    ("A", "%p"),
    ("D", "%-d"),
    ("E", "%u"),
    ("H", "%-H"),
    ("M", "%-m"),
    ("Q", "%q"),
    ("S", ""),
    ("W", "%V"),
    ("X", "%s"),
    ("Z", "%:z"),
    ("a", "%P"),
    ("d", "%w"),
    ("e", "%w"),
    ("h", "%-I"),
    ("m", "%-M"),
    ("s", "%-S"),
    ("w", "%V"),
];

/// Convert a Moment.js date format string to a strftime format string.
///
/// Handles `[literal]` escaping and longest-token-first replacement.
fn momentjs_to_strftime(mut pattern: &str) -> String {
    let mut result = String::with_capacity(pattern.len());
    while let Some(ch) = pattern.chars().next() {
        if let Some(after) = pattern.strip_prefix('[') {
            let (literal, rest) = after.split_once(']').unwrap_or((after, ""));
            result.push_str(&literal.replace('%', "%%"));
            pattern = rest;
        } else if let Some(&(token, directive)) = TOKEN_MAP
            .iter()
            .find(|&&(token, _)| pattern.starts_with(token))
        {
            result.push_str(directive);
            pattern = &pattern[token.len()..];
        } else {
            if ch == '%' {
                result.push('%');
            }
            result.push(ch);
            pattern = &pattern[ch.len_utf8()..];
        }
    }
    result
}

/// Format a `Date` using a Moment.js format string.
fn format_date(date: &Date, moment_format: &str) -> VaultResult<String> {
    strtime::format(momentjs_to_strftime(moment_format), *date).map_err(|source| {
        VaultError::InvalidDateFormat {
            format: moment_format.into(),
            source,
        }
    })
}

// ── Config reading ─────────────────────────────────────────────────────

/// Read periodic notes config from Obsidian's config files.
///
/// Resolution order:
/// 1. Periodic Notes community plugin (`.obsidian/plugins/periodic-notes/data.json`)
/// 2. Core daily-notes config (`.obsidian/daily-notes.json`) — only for `Daily`
/// 3. Built-in defaults
pub fn read_periodic_config(
    vault_root: &Path,
    period: &NotePeriod,
) -> VaultResult<PeriodicNoteConfig> {
    read_config_rooted(&VaultRoot::open(vault_root)?, period)
}

const PLUGIN_CONFIG_PATH: &str = ".obsidian/plugins/periodic-notes/data.json";
const DAILY_CONFIG_PATH: &str = ".obsidian/daily-notes.json";

pub(super) fn read_config_rooted(
    root: &VaultRoot,
    period: &NotePeriod,
) -> VaultResult<PeriodicNoteConfig> {
    resolve_config(
        read_json_config(root, Path::new(PLUGIN_CONFIG_PATH))?,
        || read_json_config(root, Path::new(DAILY_CONFIG_PATH)),
        period,
    )
}

/// Read and deserialize a JSON config file, returning `None` only if missing.
fn read_json_config<T: serde::de::DeserializeOwned>(
    root: &VaultRoot,
    path: &Path,
) -> VaultResult<Option<T>> {
    match root.read_file(path) {
        Ok(content) => parse_json_config(&content, path).map(Some),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

fn parse_json_config<T: serde::de::DeserializeOwned>(content: &str, path: &Path) -> VaultResult<T> {
    serde_json::from_str(content)
        .map_err(|error| VaultError::Other(format!("Failed to parse {}: {error}", path.display())))
}

/// Parse already-confined source bytes without assuming a native filesystem.
pub(super) fn read_config_strings(
    plugin: Option<&str>,
    daily: Option<&str>,
    period: &NotePeriod,
) -> VaultResult<PeriodicNoteConfig> {
    resolve_config(
        plugin
            .map(|content| parse_json_config(content, Path::new(PLUGIN_CONFIG_PATH)))
            .transpose()?,
        || {
            daily
                .map(|content| parse_json_config(content, Path::new(DAILY_CONFIG_PATH)))
                .transpose()
        },
        period,
    )
}

pub(super) fn plugin_config(
    raw: Option<&str>,
    period: &NotePeriod,
) -> VaultResult<Option<PeriodicNoteConfig>> {
    Ok(raw
        .map(|content| parse_json_config(content, Path::new(PLUGIN_CONFIG_PATH)))
        .transpose()?
        .and_then(|config| config_from_plugin(config, period)))
}

/// Resolve both source forms through the same precedence and conversion rules.
/// Core daily configuration is observed only when it can affect this period.
fn resolve_config(
    plugin: Option<PluginPeriodicConfig>,
    daily: impl FnOnce() -> VaultResult<Option<CoreDailyNotesConfig>>,
    period: &NotePeriod,
) -> VaultResult<PeriodicNoteConfig> {
    if let Some(config) = plugin.and_then(|config| config_from_plugin(config, period)) {
        return Ok(config);
    }
    if matches!(period, NotePeriod::Daily)
        && let Some(config) = daily()?
    {
        return Ok(PeriodicNoteConfig {
            format: config
                .format
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| default_format(period).into()),
            folder: config.folder.filter(|value| !value.is_empty()),
            template: config.template.filter(|value| !value.is_empty()),
        });
    }
    Ok(default_config(period))
}

fn config_from_plugin(
    plugin: PluginPeriodicConfig,
    period: &NotePeriod,
) -> Option<PeriodicNoteConfig> {
    let entry = match plugin {
        PluginPeriodicConfig::CalendarSets { calendar_sets } => calendar_sets
            .into_iter()
            .next()
            .and_then(|set| extract_from_calendar_set(set, period)),
        PluginPeriodicConfig::Legacy(legacy) => extract_from_legacy(*legacy, period),
    };
    entry
        .filter(|entry| entry.enabled.unwrap_or(false))
        .map(|entry| entry_to_config(entry, period))
}

fn extract_from_calendar_set(set: CalendarSet, period: &NotePeriod) -> Option<PluginPeriodEntry> {
    match period {
        NotePeriod::Daily => set.day,
        NotePeriod::Weekly => set.week,
        NotePeriod::Monthly => set.month,
        NotePeriod::Quarterly => set.quarter,
        NotePeriod::Yearly => set.year,
    }
}

fn extract_from_legacy(
    legacy: LegacyPluginConfig,
    period: &NotePeriod,
) -> Option<PluginPeriodEntry> {
    match period {
        NotePeriod::Daily => legacy.daily,
        NotePeriod::Weekly => legacy.weekly,
        NotePeriod::Monthly => legacy.monthly,
        NotePeriod::Quarterly => legacy.quarterly,
        NotePeriod::Yearly => legacy.yearly,
    }
}

fn entry_to_config(entry: PluginPeriodEntry, period: &NotePeriod) -> PeriodicNoteConfig {
    PeriodicNoteConfig {
        format: entry
            .format
            .filter(|f| !f.is_empty())
            .unwrap_or_else(|| default_format(period).to_string()),
        folder: entry.folder.filter(|f| !f.is_empty()),
        template: entry.template.filter(|t| !t.is_empty()),
    }
}

pub(super) fn filter_recent_paths(
    config: &PeriodicNoteConfig,
    paths: Vec<PathBuf>,
    limit: usize,
) -> VaultResult<Vec<PathBuf>> {
    let folder = VaultPath::parse(config.folder.as_deref().unwrap_or(""))?;
    let format = momentjs_to_strftime(&config.format);
    let mut dated = Vec::new();
    for path in paths {
        let text = path
            .to_str()
            .ok_or_else(|| VaultError::InvalidPath("vault paths must be UTF-8".into()))?;
        let relative = if folder.as_str().is_empty() {
            text
        } else {
            text.strip_prefix(folder.as_str())
                .and_then(|suffix| suffix.strip_prefix('/'))
                .ok_or_else(|| VaultError::OutsideVault(path.clone()))?
        };
        let Some(stem) = relative.strip_suffix(".md") else {
            continue;
        };
        if let Some(date) = try_parse_date(stem, &format) {
            dated.push((date, path))
        }
    }
    dated.sort_by_key(|(date, _)| std::cmp::Reverse(*date));
    dated.truncate(limit);
    Ok(dated.into_iter().map(|(_, path)| path).collect())
}

// ── Path derivation ────────────────────────────────────────────────────

/// Derive the file path for a periodic note given a date.
/// Returns path relative to vault root.
pub fn periodic_note_path(config: &PeriodicNoteConfig, date: &Date) -> VaultResult<PathBuf> {
    let filename = format!("{}.md", format_date(date, &config.format)?);
    logical_join(
        Path::new(config.folder.as_deref().unwrap_or("")),
        Path::new(&filename),
    )
}

/// Get the file path for the current period's periodic note.
pub fn current_periodic_note_path(
    config: &PeriodicNoteConfig,
    _period: &NotePeriod,
) -> VaultResult<PathBuf> {
    let today = ZonedDateTime::now().date();
    periodic_note_path(config, &today)
}

// ── List recent periodic notes ─────────────────────────────────────────

/// List recent periodic notes by scanning the configured folder
/// and parsing filenames back to dates. Returns sorted newest-first.
pub fn list_recent_periodic_notes(
    vault_root: &Path,
    config: &PeriodicNoteConfig,
    limit: usize,
) -> VaultResult<Vec<PathBuf>> {
    list_rooted(&VaultRoot::open(vault_root)?, config, limit)
}

pub(super) fn list_rooted(
    root: &VaultRoot,
    config: &PeriodicNoteConfig,
    limit: usize,
) -> VaultResult<Vec<PathBuf>> {
    let folder = Path::new(config.folder.as_deref().unwrap_or(""));
    let directory = match root.resolve_existing(folder) {
        Ok(resolved) => resolved.relative,
        Err(error) if error.is_not_found() => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let pattern = momentjs_to_strftime(&config.format);
    let mut dated_paths = Vec::new();
    root.visit_entries(
        &directory,
        true,
        |_| true, // Explicit date formats can include dot-prefixed directories.
        || Ok(()),
        |path, is_file| {
            if is_file && path.extension().is_some_and(|ext| ext == "md") {
                let relative = path
                    .strip_prefix(&directory)
                    .map_err(|_| VaultError::OutsideVault(path.to_owned()))?;
                let stem = relative.with_extension("");
                let text = stem
                    .to_string_lossy()
                    .replace(std::path::MAIN_SEPARATOR, "/");
                if let Some(date) = try_parse_date(&text, &pattern) {
                    dated_paths.push((date, folder.join(relative)));
                }
            }
            Ok(())
        },
    )?;
    dated_paths.sort_by_key(|x| std::cmp::Reverse(x.0));
    dated_paths.truncate(limit);

    Ok(dated_paths.into_iter().map(|(_, p)| p).collect())
}

// In filenames Z and ZZ end at minutes, even before another numeric field.
// Jiff's offset parser would also consume the next two digits as seconds.
static FILENAME_OFFSET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*([-+−])([0-9]{2})[:\s]*([0-5][0-9])").expect("valid filename offset regex")
});

/// Parse the full relative stem, including any date fields in parent folders.
fn try_parse_date(stem: &str, pattern: &str) -> Option<Date> {
    // A folder and its filename can specify the same field. Parsing the whole
    // pattern at once would let the last value silently replace earlier ones.
    fn record<T: Copy + Eq>(field: &mut Option<T>, value: T) -> Option<()> {
        (*field.get_or_insert(value) == value).then_some(())
    }

    let (mut year, mut short_year, mut month, mut day) = (None, None, None, None);
    let (mut iso_year, mut week, mut weekday, mut quarter) = (None, None, None, None);
    let (mut hour, mut pm, mut minute, mut second) = (None, None, None, None);
    let (mut offset, mut timestamp) = (None, None);
    let (mut input, mut format) = (stem, pattern);
    while let Some(index) = format.find('%') {
        let (literal, rest) = format.split_at(index);
        if !literal.is_empty() {
            let (_, n) = BrokenDownTime::parse_prefix(literal, input).ok()?;
            input = &input[n..];
        }
        let width = if rest.starts_with("%-") || rest.starts_with("%:") {
            3
        } else {
            2
        };
        let (token, tail) = rest.split_at_checked(width)?;
        format = tail;

        // Jiff formats quarters but has no quarter field in its parser.
        if token == "%q" {
            let digit = *input.as_bytes().first()?;
            if !matches!(digit, b'1'..=b'4') {
                return None;
            }
            record(&mut quarter, (digit - b'0') as i8)?;
            input = &input[1..];
            continue;
        }
        if matches!(token, "%z" | "%:z") {
            let (raw, [sign, hours, minutes]) = FILENAME_OFFSET.captures(input)?.extract();
            // Offsets only constrain repeated fields. They never shift the calendar day.
            let value = hours.parse::<i16>().ok()? * 60 + minutes.parse::<i16>().ok()?;
            record(&mut offset, if sign == "+" { value } else { -value })?;
            input = &input[raw.len()..];
            continue;
        }
        // Long names also accept the usual English abbreviations.
        let (part, n) = BrokenDownTime::parse_prefix(token, input)
            .or_else(|error| match token {
                "%B" => BrokenDownTime::parse_prefix("%b", input),
                "%A" => BrokenDownTime::parse_prefix("%a", input),
                _ => Err(error),
            })
            .ok()?;
        match token {
            "%Y" => record(&mut year, part.year()?)?,
            "%y" => record(&mut short_year, part.year()? % 100)?,
            "%m" | "%-m" | "%b" | "%B" => record(&mut month, part.month()?)?,
            "%d" | "%-d" => record(&mut day, part.day()?)?,
            "%G" => record(&mut iso_year, part.iso_week_year()?)?,
            "%V" => record(&mut week, part.iso_week()?)?,
            "%u" | "%w" | "%a" | "%A" => record(&mut weekday, part.weekday()?)?,
            // Clock fields constrain existing names even though only the
            // calendar date determines their position in the listing.
            "%H" | "%-H" => {
                let h = part.hour()?;
                record(&mut hour, h % 12)?;
                record(&mut pm, h >= 12)?;
            }
            "%I" | "%-I" => record(&mut hour, part.hour()? % 12)?,
            "%p" | "%P" => record(&mut pm, part.meridiem()? == strtime::Meridiem::PM)?,
            "%M" | "%-M" => record(&mut minute, part.minute()?)?,
            "%S" | "%-S" => record(&mut second, input[..n].trim().parse::<i8>().ok()?)?,
            "%s" if input[..n]
                .trim()
                .starts_with(|ch: char| ch.is_ascii_digit()) =>
            {
                record(&mut timestamp, part.timestamp()?)?
            }
            "%%" => {}
            _ => return None,
        }
        input = &input[n..];
    }
    strtime::parse(format, input).ok()?;

    // YY rolls over at 70. Quarter names always use 20xx. With only a
    // short calendar year next to an ISO week, check the last two digits.
    let calendar_year = year.or_else(|| {
        let n = short_year?;
        let century = if quarter.is_some() || n < 70 {
            2000
        } else {
            1900
        };
        Some(century + n)
    });
    if quarter.is_some() || (month.is_some() && day.is_some()) {
        year = calendar_year;
    }

    // A week can span two calendar folders. Use the first day that agrees
    // with every supplied field, including an explicit weekday or quarter.
    let agrees = |date: Date| {
        year.is_none_or(|y| date.year() == y)
            && short_year.is_none_or(|y| date.year() >= 0 && date.year() % 100 == y)
            && month.is_none_or(|m| date.month() == m)
            && day.is_none_or(|d| date.day() == d)
            && weekday.is_none_or(|d| date.weekday() == d)
            && iso_year.is_none_or(|y| date.iso_week_date().year() == y)
            && week.is_none_or(|w| date.iso_week_date().week() == w)
            && quarter.is_none_or(|q| (date.month() - 1) / 3 + 1 == q)
    };
    let date = if let (Some(y), Some(w)) = (iso_year, week) {
        (1..=7).find_map(|n| {
            let d = Weekday::from_monday_one_offset(n).ok()?;
            let date = ISOWeekDate::new(y, w, d).ok()?.date();
            agrees(date).then_some(date)
        })?
    } else {
        let y = calendar_year?;
        let m = month.unwrap_or_else(|| quarter.map_or(1, |q| 1 + (q - 1) * 3));
        let d = if month.is_some() || quarter.is_some() {
            day.unwrap_or(1)
        } else {
            1
        };
        let date = Date::new(y, m, d).ok()?;
        agrees(date).then_some(date)?
    };
    if quarter.is_some() && strtime::format(pattern, date).ok()? != stem {
        // Keep configured widths for quarter names, even with numeric fields.
        return None;
    }
    Some(date)
}

// ── Template expansion ─────────────────────────────────────────────────

/// Read a template file and expand template variables:
/// `{{date}}`, `{{date:FORMAT}}`, `{{title}}`, `{{time}}`, `{{time:FORMAT}}`.
///
/// If `template_path` has no file extension, `.md` is appended automatically.
pub fn expand_template(
    vault_root: &Path,
    template_path: &Path,
    date: &Date,
    title: &str,
) -> VaultResult<String> {
    expand_rooted(&VaultRoot::open(vault_root)?, template_path, date, title)
}

pub(super) fn expand_rooted(
    root: &VaultRoot,
    template_path: &Path,
    date: &Date,
    title: &str,
) -> VaultResult<String> {
    let relative_path = if template_path.extension().is_none() {
        template_path.with_extension("md")
    } else {
        template_path.to_path_buf()
    };
    let content = root.read_file(&relative_path)?;
    expand_template_string(&content, date, title)
}

static TEMPLATE_FORMAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{\{(date|time):([^}]+)\}\}").expect("valid template format regex")
});

pub(super) fn expand_template_string(
    content: &str,
    date: &Date,
    title: &str,
) -> VaultResult<String> {
    let now = ZonedDateTime::now();
    let mut result = String::with_capacity(content.len());
    let mut cursor = 0;
    for captures in TEMPLATE_FORMAT_RE.captures_iter(content) {
        let matched = captures
            .get(0)
            .expect("regex capture always has a full match");
        result.push_str(&content[cursor..matched.start()]);
        if &captures[1] == "time" {
            BrokenDownTime::from(&now)
                .format(momentjs_to_strftime(&captures[2]), &mut result)
                .map_err(|error| {
                    VaultError::Other(format!("time template formatting failed: {error}"))
                })?;
        } else {
            result.push_str(&format_date(date, &captures[2])?);
        }
        cursor = matched.end();
    }
    result.push_str(&content[cursor..]);
    let result = result.replace("{{title}}", title);
    let result = result.replace("{{date}}", &format_date(date, "YYYY-MM-DD")?);
    Ok(result.replace("{{time}}", &now.strftime("%H:%M").to_string()))
}

// ── Tests ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    // ── momentjs_to_strftime ─────────────────────────────────────────────

    #[test]
    fn momentjs_daily_format() {
        assert_eq!(momentjs_to_strftime("YYYY-MM-DD"), "%Y-%m-%d");
    }

    #[test]
    fn momentjs_full_month_and_weekday() {
        assert_eq!(momentjs_to_strftime("dddd, MMMM D, YYYY"), "%A, %B %-d, %Y");
    }

    #[test]
    fn momentjs_time_tokens() {
        assert_eq!(momentjs_to_strftime("HH:mm:ss"), "%H:%M:%S");
    }

    #[test]
    fn momentjs_bracket_escaping() {
        assert_eq!(momentjs_to_strftime("gggg-[W]ww"), "%G-W%V");
    }

    #[test]
    fn momentjs_quarter_format() {
        assert_eq!(momentjs_to_strftime("YYYY-[Q]Q"), "%Y-Q%q");
    }

    #[test]
    fn momentjs_two_digit_year() {
        assert_eq!(momentjs_to_strftime("YY"), "%y");
    }

    #[test]
    fn momentjs_short_month() {
        assert_eq!(momentjs_to_strftime("MMM"), "%b");
    }

    #[test]
    fn momentjs_12hour_format() {
        assert_eq!(momentjs_to_strftime("hh:mm A"), "%I:%M %p");
    }

    #[test]
    fn momentjs_multiple_brackets() {
        assert_eq!(
            momentjs_to_strftime("[Today is] dddd [the] Do [of] MMMM"),
            "Today is %A the %-d of %B"
        );
    }

    #[test]
    fn momentjs_monthly() {
        assert_eq!(momentjs_to_strftime("YYYY-MM"), "%Y-%m");
    }

    #[test]
    fn momentjs_yearly() {
        assert_eq!(momentjs_to_strftime("YYYY"), "%Y");
    }

    // ── format_date ────────────────────────────────────────────────────

    #[test]
    fn format_date_daily() {
        let d = jiff::civil::date(2026, 3, 19);
        assert_eq!(format_date(&d, "YYYY-MM-DD").unwrap(), "2026-03-19");
    }

    #[test]
    fn format_date_quarter_q1() {
        let d = jiff::civil::date(2026, 3, 19);
        assert_eq!(format_date(&d, "YYYY-[Q]Q").unwrap(), "2026-Q1");
    }

    #[test]
    fn format_date_quarter_q2() {
        let d = jiff::civil::date(2026, 6, 15);
        assert_eq!(format_date(&d, "YYYY-[Q]Q").unwrap(), "2026-Q2");
    }

    #[test]
    fn format_date_quarter_q3() {
        let d = jiff::civil::date(2026, 9, 1);
        assert_eq!(format_date(&d, "YYYY-[Q]Q").unwrap(), "2026-Q3");
    }

    #[test]
    fn format_date_quarter_q4() {
        let d = jiff::civil::date(2026, 12, 31);
        assert_eq!(format_date(&d, "YYYY-[Q]Q").unwrap(), "2026-Q4");
    }

    #[test]
    fn format_date_monthly() {
        let d = jiff::civil::date(2026, 3, 19);
        assert_eq!(format_date(&d, "YYYY-MM").unwrap(), "2026-03");
    }

    #[test]
    fn format_date_yearly() {
        let d = jiff::civil::date(2026, 3, 19);
        assert_eq!(format_date(&d, "YYYY").unwrap(), "2026");
    }

    #[test]
    fn format_date_full_text() {
        let d = jiff::civil::date(2026, 3, 19);
        assert_eq!(
            format_date(&d, "dddd, MMMM D, YYYY").unwrap(),
            "Thursday, March 19, 2026"
        );
    }

    // ── periodic_note_path ─────────────────────────────────────────────

    #[test]
    fn path_with_folder() {
        let config = PeriodicNoteConfig {
            format: "YYYY-MM-DD".to_string(),
            folder: Some("Daily".to_string()),
            template: None,
        };
        let d = jiff::civil::date(2026, 3, 19);
        assert_eq!(
            periodic_note_path(&config, &d).unwrap(),
            PathBuf::from("Daily/2026-03-19.md")
        );
    }

    #[test]
    fn path_without_folder() {
        let config = PeriodicNoteConfig {
            format: "YYYY-MM-DD".to_string(),
            folder: None,
            template: None,
        };
        let d = jiff::civil::date(2026, 3, 19);
        assert_eq!(
            periodic_note_path(&config, &d).unwrap(),
            PathBuf::from("2026-03-19.md")
        );
    }

    #[test]
    fn path_quarterly() {
        let config = PeriodicNoteConfig {
            format: "YYYY-[Q]Q".to_string(),
            folder: Some("Quarterly".to_string()),
            template: None,
        };
        let d = jiff::civil::date(2026, 7, 1);
        assert_eq!(
            periodic_note_path(&config, &d).unwrap(),
            PathBuf::from("Quarterly/2026-Q3.md")
        );
    }

    #[test]
    fn path_empty_folder_treated_as_none() {
        let config = PeriodicNoteConfig {
            format: "YYYY-MM-DD".to_string(),
            folder: Some(String::new()),
            template: None,
        };
        let d = jiff::civil::date(2026, 1, 1);
        assert_eq!(
            periodic_note_path(&config, &d).unwrap(),
            PathBuf::from("2026-01-01.md")
        );
    }

    #[test]
    fn periodic_paths_preserve_source_names_and_slash_separators() {
        let config = PeriodicNoteConfig {
            format: "[a:]YYYY/MM/DD".into(),
            folder: Some("CON/Journal".into()),
            template: None,
        };
        let date = jiff::civil::date(2026, 3, 19);
        assert_eq!(
            periodic_note_path(&config, &date).unwrap().to_str(),
            Some("CON/Journal/a:2026/03/19.md")
        );
        assert_eq!(
            filter_recent_paths(
                &config,
                vec![
                    PathBuf::from("CON/Journal/a:2026/03/18.md"),
                    PathBuf::from("CON/Journal/a:2026/03/19.md"),
                    PathBuf::from("CON/Journal/a:2026/03/20.txt"),
                ],
                1,
            )
            .unwrap(),
            vec![PathBuf::from("CON/Journal/a:2026/03/19.md")]
        );
    }

    #[test]
    fn recent_source_paths_require_an_exact_folder_boundary() {
        let mut config = default_config(&NotePeriod::Daily);
        config.folder = Some("a:b".into());
        assert!(matches!(
            filter_recent_paths(&config, vec![PathBuf::from("a:bc/2026-03-19.md")], 10),
            Err(VaultError::OutsideVault(_))
        ));
        assert_eq!(
            filter_recent_paths(&config, vec![PathBuf::from("a:b/2026-03-19.md")], 10).unwrap(),
            vec![PathBuf::from("a:b/2026-03-19.md")]
        );
    }

    // ── read_periodic_config ───────────────────────────────────────────

    #[test]
    fn config_defaults_when_no_files() {
        let tmp = TempDir::new().unwrap();
        let config = read_periodic_config(tmp.path(), &NotePeriod::Daily).unwrap();
        assert_eq!(config.format, "YYYY-MM-DD");
        assert!(config.folder.is_none());
        assert!(config.template.is_none());
    }

    #[test]
    fn config_defaults_weekly() {
        let tmp = TempDir::new().unwrap();
        let config = read_periodic_config(tmp.path(), &NotePeriod::Weekly).unwrap();
        assert_eq!(config.format, "gggg-[W]ww");
    }

    #[test]
    fn config_defaults_monthly() {
        let tmp = TempDir::new().unwrap();
        let config = read_periodic_config(tmp.path(), &NotePeriod::Monthly).unwrap();
        assert_eq!(config.format, "YYYY-MM");
    }

    #[test]
    fn config_defaults_quarterly() {
        let tmp = TempDir::new().unwrap();
        let config = read_periodic_config(tmp.path(), &NotePeriod::Quarterly).unwrap();
        assert_eq!(config.format, "YYYY-[Q]Q");
    }

    #[test]
    fn config_defaults_yearly() {
        let tmp = TempDir::new().unwrap();
        let config = read_periodic_config(tmp.path(), &NotePeriod::Yearly).unwrap();
        assert_eq!(config.format, "YYYY");
    }

    #[cfg(unix)]
    #[test]
    fn configuration_symlinks_cannot_import_external_settings() {
        use std::os::unix::fs::symlink;
        let vault = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let source = outside.path().join("settings.json");
        std::fs::write(&source, r#"{"enabled":true,"folder":"PRIVATE_CONTENT"}"#).unwrap();
        for name in [
            ".obsidian/plugins/periodic-notes/data.json",
            ".obsidian/daily-notes.json",
        ] {
            let path = vault.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(&source, &path).unwrap();
            let error = read_periodic_config(vault.path(), &NotePeriod::Daily).unwrap_err();
            assert!(!error.to_string().contains("PRIVATE_CONTENT"));
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn config_core_daily() {
        let tmp = TempDir::new().unwrap();
        let obsidian = tmp.path().join(".obsidian");
        fs::create_dir_all(&obsidian).unwrap();
        fs::write(
            obsidian.join("daily-notes.json"),
            r#"{"format":"DD-MM-YYYY","folder":"Journal","template":"Templates/Day"}"#,
        )
        .unwrap();

        let config = read_periodic_config(tmp.path(), &NotePeriod::Daily).unwrap();
        assert_eq!(config.format, "DD-MM-YYYY");
        assert_eq!(config.folder.as_deref(), Some("Journal"));
        assert_eq!(config.template.as_deref(), Some("Templates/Day"));
    }

    #[test]
    fn config_core_daily_empty_format_uses_default() {
        let tmp = TempDir::new().unwrap();
        let obsidian = tmp.path().join(".obsidian");
        fs::create_dir_all(&obsidian).unwrap();
        fs::write(
            obsidian.join("daily-notes.json"),
            r#"{"format":"","folder":"Journal"}"#,
        )
        .unwrap();

        let config = read_periodic_config(tmp.path(), &NotePeriod::Daily).unwrap();
        assert_eq!(config.format, "YYYY-MM-DD");
        assert_eq!(config.folder.as_deref(), Some("Journal"));
    }

    #[test]
    fn config_plugin_legacy_overrides_core() {
        let tmp = TempDir::new().unwrap();
        let obsidian = tmp.path().join(".obsidian");
        fs::create_dir_all(&obsidian).unwrap();
        fs::write(
            obsidian.join("daily-notes.json"),
            r#"{"format":"DD-MM-YYYY","folder":"Journal"}"#,
        )
        .unwrap();

        let plugin_dir = obsidian.join("plugins").join("periodic-notes");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("data.json"),
            r#"{"daily":{"enabled":true,"format":"YYYY/MM/DD","folder":"Daily","templatePath":""}}"#,
        )
        .unwrap();

        let config = read_periodic_config(tmp.path(), &NotePeriod::Daily).unwrap();
        assert_eq!(config.format, "YYYY/MM/DD");
        assert_eq!(config.folder.as_deref(), Some("Daily"));
        assert!(config.template.is_none()); // empty templatePath → None
    }

    #[test]
    fn config_plugin_calendar_sets() {
        let tmp = TempDir::new().unwrap();
        let plugin_dir = tmp.path().join(".obsidian/plugins/periodic-notes");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("data.json"),
            r#"{"calendarSets":[{"id":"default","ctime":"2026-01-01","week":{"enabled":true,"format":"GGGG-[W]WW","folder":"Weekly","openAtStartup":false}}]}"#,
        )
        .unwrap();

        let config = read_periodic_config(tmp.path(), &NotePeriod::Weekly).unwrap();
        assert_eq!(config.format, "GGGG-[W]WW");
        assert_eq!(config.folder.as_deref(), Some("Weekly"));
    }

    #[test]
    fn config_plugin_disabled_falls_to_default() {
        let tmp = TempDir::new().unwrap();
        let plugin_dir = tmp.path().join(".obsidian/plugins/periodic-notes");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("data.json"),
            r#"{"weekly":{"enabled":false,"format":"gggg-[W]ww","folder":"W"}}"#,
        )
        .unwrap();

        let config = read_periodic_config(tmp.path(), &NotePeriod::Weekly).unwrap();
        assert_eq!(config.format, "gggg-[W]ww");
        assert!(config.folder.is_none());
    }

    #[test]
    fn confined_files_and_source_strings_share_configuration_resolution() {
        let cases = [
            (None, None),
            (None, Some(r#"{"format":"","folder":"Core","template":""}"#)),
            (
                Some(
                    r#"{"daily":{"enabled":true,"format":"","folder":"Plugin","templatePath":"Templates/Daily"},"weekly":{"enabled":true,"folder":"Weekly"},"monthly":{"enabled":true},"quarterly":{"enabled":true},"yearly":{"enabled":true}}"#,
                ),
                Some("invalid unused daily JSON"),
            ),
            (
                Some(
                    r#"{"daily":{"enabled":false,"folder":"Disabled"},"weekly":{"format":"YYYY","folder":"NotEnabled"}}"#,
                ),
                Some(r#"{"format":"DD-MM-YYYY","folder":"Core","template":"Templates/Core"}"#),
            ),
            (
                Some(
                    r#"{"calendarSets":[{"day":{"enabled":false},"week":{"enabled":true,"format":"GGGG-[W]WW","folder":"First"}},{"day":{"enabled":true,"folder":"Ignored"},"month":{"enabled":true,"folder":"Ignored"}}]}"#,
                ),
                Some(r#"{"format":"YYYY/MM/DD","folder":"Core"}"#),
            ),
        ];
        for (plugin, daily) in cases {
            let vault = TempDir::new().unwrap();
            for (path, content) in [(PLUGIN_CONFIG_PATH, plugin), (DAILY_CONFIG_PATH, daily)] {
                if let Some(content) = content {
                    let path = vault.path().join(path);
                    fs::create_dir_all(path.parent().unwrap()).unwrap();
                    fs::write(path, content).unwrap();
                }
            }
            let root = VaultRoot::open(vault.path()).unwrap();
            for period in [
                NotePeriod::Daily,
                NotePeriod::Weekly,
                NotePeriod::Monthly,
                NotePeriod::Quarterly,
                NotePeriod::Yearly,
            ] {
                let native = read_config_rooted(&root, &period).unwrap();
                let source = read_config_strings(plugin, daily, &period).unwrap();
                assert_eq!(
                    (native.format, native.folder, native.template),
                    (source.format, source.folder, source.template),
                );
            }
        }
    }

    #[test]
    fn source_and_native_configuration_errors_name_the_same_path() {
        for (plugin, daily, expected_path) in [
            (Some("{"), None, PLUGIN_CONFIG_PATH),
            (None, Some("{"), DAILY_CONFIG_PATH),
        ] {
            let vault = TempDir::new().unwrap();
            let path = vault.path().join(expected_path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "{").unwrap();
            let root = VaultRoot::open(vault.path()).unwrap();
            let native = read_config_rooted(&root, &NotePeriod::Daily).unwrap_err();
            let source = read_config_strings(plugin, daily, &NotePeriod::Daily).unwrap_err();
            assert_eq!(native.to_string(), source.to_string());
            assert!(source.to_string().contains(expected_path));
        }
    }

    #[test]
    fn plugin_precedence_avoids_observing_unused_core_configuration() {
        let vault = TempDir::new().unwrap();
        let plugin = r#"{"daily":{"enabled":true,"folder":"Plugin"}}"#;
        let path = vault.path().join(PLUGIN_CONFIG_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, plugin).unwrap();
        // Reading a directory as a settings file must fail if it is consulted.
        fs::create_dir(vault.path().join(DAILY_CONFIG_PATH)).unwrap();
        let root = VaultRoot::open(vault.path()).unwrap();
        assert_eq!(
            read_config_rooted(&root, &NotePeriod::Daily)
                .unwrap()
                .folder
                .as_deref(),
            Some("Plugin")
        );
        assert_eq!(
            read_config_strings(Some(plugin), Some("{"), &NotePeriod::Daily)
                .unwrap()
                .folder
                .as_deref(),
            Some("Plugin")
        );
        assert_eq!(
            plugin_config(Some(plugin), &NotePeriod::Daily)
                .unwrap()
                .unwrap()
                .folder
                .as_deref(),
            Some("Plugin")
        );
        assert!(plugin_config(None, &NotePeriod::Daily).unwrap().is_none());
        assert!(plugin_config(Some("{"), &NotePeriod::Daily).is_err());
    }

    // ── list_recent_periodic_notes ─────────────────────────────────────

    #[test]
    fn list_daily_sorted_and_limited() {
        let tmp = TempDir::new().unwrap();
        let daily = tmp.path().join("Daily");
        fs::create_dir_all(&daily).unwrap();
        fs::write(daily.join("2026-03-19.md"), "").unwrap();
        fs::write(daily.join("2026-03-18.md"), "").unwrap();
        fs::write(daily.join("2026-03-17.md"), "").unwrap();
        fs::write(daily.join("not-a-date.md"), "").unwrap();
        fs::write(daily.join("readme.txt"), "").unwrap();

        let config = PeriodicNoteConfig {
            format: "YYYY-MM-DD".to_string(),
            folder: Some("Daily".to_string()),
            template: None,
        };
        let result = list_recent_periodic_notes(tmp.path(), &config, 2).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], PathBuf::from("Daily/2026-03-19.md"));
        assert_eq!(result[1], PathBuf::from("Daily/2026-03-18.md"));
    }

    #[test]
    fn list_monthly() {
        let tmp = TempDir::new().unwrap();
        let monthly = tmp.path().join("Monthly");
        fs::create_dir_all(&monthly).unwrap();
        fs::write(monthly.join("2026-03.md"), "").unwrap();
        fs::write(monthly.join("2026-02.md"), "").unwrap();
        fs::write(monthly.join("2026-01.md"), "").unwrap();

        let config = PeriodicNoteConfig {
            format: "YYYY-MM".to_string(),
            folder: Some("Monthly".to_string()),
            template: None,
        };
        let result = list_recent_periodic_notes(tmp.path(), &config, 10).unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0], PathBuf::from("Monthly/2026-03.md"));
        assert_eq!(result[1], PathBuf::from("Monthly/2026-02.md"));
        assert_eq!(result[2], PathBuf::from("Monthly/2026-01.md"));
    }

    #[test]
    fn list_quarterly() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("Q");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("2026-Q1.md"), "").unwrap();
        fs::write(dir.join("2025-Q4.md"), "").unwrap();

        let config = PeriodicNoteConfig {
            format: "YYYY-[Q]Q".to_string(),
            folder: Some("Q".to_string()),
            template: None,
        };
        let result = list_recent_periodic_notes(tmp.path(), &config, 10).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], PathBuf::from("Q/2026-Q1.md"));
        assert_eq!(result[1], PathBuf::from("Q/2025-Q4.md"));
    }

    #[test]
    fn periodic_lists_check_adjacent_repeated_and_escaped_fields() {
        for (format, first, second, mismatched) in [
            (
                "YYYY-MM-DD ZZHH",
                "Q/2026-04-03 +030018.md",
                "Q/2026-04-04 -033023.md",
                "Q/2026-04-05 +030024.md",
            ),
            (
                "YYYY-MM-DD ZHH ZZ",
                "Q/2026-04-03 −03 3018 -0330.md",
                "Q/2026-04-04 +000023 -0000.md",
                "Q/2026-04-05 +030018 +0330.md",
            ),
            (
                "YYYY/YYYY-[Q]Q",
                "Q/2025/2025-Q4.md",
                "Q/2026/2026-Q1.md",
                "Q/2025/2026-Q1.md",
            ),
            (
                "YYYY-[Q]Q/YYYY",
                "Q/2025-Q4/2025.md",
                "Q/2026-Q1/2026.md",
                "Q/2025-Q4/2026.md",
            ),
            (
                "[100%] YYYY-[Q]Q",
                "Q/100% 2025-Q4.md",
                "Q/100% 2026-Q1.md",
                "Q/100%% 2026-Q1.md",
            ),
            (
                "YYYY/[Q]Q/YYYY-MM-DD",
                "Q/2026/Q1/2026-03-01.md",
                "Q/2026/Q1/2026-03-15.md",
                "Q/2026/Q2/2026-03-15.md",
            ),
            (
                "[Q]Q/GGGG-[W]WW-E",
                "Q/Q2/2026-W15-5.md",
                "Q/Q2/2026-W16-3.md",
                "Q/Q1/2026-W15-5.md",
            ),
            (
                "[Q]Q/GGGG-[W]WW",
                "Q/Q4/2020-W53.md",
                "Q/Q1/2020-W53.md",
                "Q/Q2/2020-W53.md",
            ),
            (
                "YYYY-MM/GGGG-[W]WW",
                "Q/2020-12/2020-W53.md",
                "Q/2021-01/2020-W53.md",
                "Q/2021-02/2020-W53.md",
            ),
        ] {
            let config = PeriodicNoteConfig {
                format: format.into(),
                folder: Some("Q".into()),
                template: None,
            };
            let tmp = TempDir::new().unwrap();
            let paths = [first, mismatched, second].map(PathBuf::from);
            for path in &paths {
                let file = tmp.path().join(path);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, "").unwrap();
            }
            let expected = [second, first].map(PathBuf::from);
            assert_eq!(
                list_recent_periodic_notes(tmp.path(), &config, 10).unwrap(),
                expected
            );
            assert_eq!(
                filter_recent_paths(&config, paths.into(), 10).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn offset_minutes_end_before_adjacent_clock_fields() {
        let day = Some(jiff::civil::date(2026, 4, 3));
        for token in ["Z", "ZZ"] {
            let pattern = momentjs_to_strftime(&format!("YYYY-MM-DD {token}HHmm"));
            for value in ["+03001850", "+03:001850", "−03:301850"] {
                assert_eq!(
                    try_parse_date(&format!("2026-04-03 {value}"), &pattern),
                    day
                );
            }
            for value in ["+03601850", "+03:00185000", "+03:00:301850"] {
                assert!(try_parse_date(&format!("2026-04-03 {value}"), &pattern).is_none());
            }
        }
    }

    #[test]
    fn short_quarter_years_sort_in_the_same_century() {
        let config = PeriodicNoteConfig {
            format: "YY-[Q]Q".into(),
            folder: None,
            template: None,
        };
        let paths = ["69-Q4.md", "70-Q1.md", "2026-Q1.md", "1-Q1.md"].map(PathBuf::from);
        let expected = ["70-Q1.md", "69-Q4.md"].map(PathBuf::from);
        assert_eq!(
            filter_recent_paths(&config, paths.into(), 10).unwrap(),
            expected
        );
    }

    #[test]
    fn list_yearly() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("Yearly");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("2026.md"), "").unwrap();
        fs::write(dir.join("2025.md"), "").unwrap();
        fs::write(dir.join("2024.md"), "").unwrap();

        let config = PeriodicNoteConfig {
            format: "YYYY".to_string(),
            folder: Some("Yearly".to_string()),
            template: None,
        };
        let result = list_recent_periodic_notes(tmp.path(), &config, 2).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0], PathBuf::from("Yearly/2026.md"));
        assert_eq!(result[1], PathBuf::from("Yearly/2025.md"));
    }

    #[test]
    fn list_nonexistent_folder_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let config = PeriodicNoteConfig {
            format: "YYYY-MM-DD".to_string(),
            folder: Some("Nonexistent".to_string()),
            template: None,
        };
        let result = list_recent_periodic_notes(tmp.path(), &config, 10).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn list_no_folder_scans_vault_root() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("2026-03-19.md"), "").unwrap();
        fs::write(tmp.path().join("2026-03-18.md"), "").unwrap();

        let config = PeriodicNoteConfig {
            format: "YYYY-MM-DD".to_string(),
            folder: None,
            template: None,
        };
        let result = list_recent_periodic_notes(tmp.path(), &config, 10).unwrap();
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn list_rejects_folders_outside_vault() {
        let tmp = TempDir::new().unwrap();
        let vault = tmp.path().join("vault");
        let outside = tmp.path().join("outside/Daily");
        fs::create_dir_all(vault.join("Daily")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("2026-03-19.md"), "outside note").unwrap();

        for folder in [
            "../outside/Daily",
            "Daily/../../outside/Daily",
            "../missing",
        ] {
            let mut config = default_config(&NotePeriod::Daily);
            config.folder = Some(folder.into());
            for limit in [0, 10] {
                assert!(matches!(
                    list_recent_periodic_notes(&vault, &config, limit),
                    Err(VaultError::OutsideVault(_))
                ));
            }
        }

        let mut config = default_config(&NotePeriod::Daily);
        config.folder = Some(outside.to_string_lossy().into_owned());
        assert!(matches!(
            list_recent_periodic_notes(&vault, &config, 10),
            Err(VaultError::InvalidPath(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn list_rejects_outside_folder_symlinks() {
        let tmp = TempDir::new().unwrap();
        let vault = tmp.path().join("vault");
        let outside = tmp.path().join("vault-other/Daily");
        fs::create_dir_all(&vault).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("2026-03-19.md"), "outside note").unwrap();
        std::os::unix::fs::symlink(&outside, vault.join("Daily")).unwrap();
        std::os::unix::fs::symlink(outside.parent().unwrap(), vault.join("Alias")).unwrap();

        for folder in ["Daily", "Alias/Daily", "Alias/Missing"] {
            let mut config = default_config(&NotePeriod::Daily);
            config.folder = Some(folder.into());
            assert!(matches!(
                list_recent_periodic_notes(&vault, &config, 10),
                Err(VaultError::OutsideVault(_))
            ));
        }

        if vault.join("daily").is_dir() {
            let mut config = default_config(&NotePeriod::Daily);
            config.folder = Some("daily".into());
            assert!(matches!(
                list_recent_periodic_notes(&vault, &config, 10),
                Err(VaultError::OutsideVault(_))
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn list_allows_in_vault_folder_symlinks() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("Journal")).unwrap();
        fs::write(tmp.path().join("Journal/2026-03-19.md"), "note").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("Journal"), tmp.path().join("Daily")).unwrap();
        let mut config = default_config(&NotePeriod::Daily);
        config.folder = Some("Daily".into());

        assert_eq!(
            list_recent_periodic_notes(tmp.path(), &config, 10).unwrap(),
            vec![PathBuf::from("Daily/2026-03-19.md")]
        );
    }

    #[test]
    fn list_preserves_native_folder_case_matching() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("Daily")).unwrap();
        fs::write(tmp.path().join("Daily/2026-03-19.md"), "note").unwrap();
        let mut config = default_config(&NotePeriod::Daily);
        config.folder = Some("daily".into());

        let result = list_recent_periodic_notes(tmp.path(), &config, 10).unwrap();
        if tmp.path().join("daily").is_dir() {
            assert_eq!(result, vec![PathBuf::from("daily/2026-03-19.md")]);
        } else {
            assert!(result.is_empty());
        }
    }

    #[test]
    fn list_resolves_unicode_equivalent_folder_names() {
        let tmp = TempDir::new().unwrap();
        let decomposed = "Cafe\u{301}";
        fs::create_dir(tmp.path().join(decomposed)).unwrap();
        fs::write(tmp.path().join(decomposed).join("2026-03-19.md"), "note").unwrap();
        let mut config = default_config(&NotePeriod::Daily);
        config.folder = Some("Caf\u{e9}".into());

        assert_eq!(
            list_recent_periodic_notes(tmp.path(), &config, 10).unwrap(),
            vec![PathBuf::from("Caf\u{e9}/2026-03-19.md")]
        );
    }

    // ── expand_template ────────────────────────────────────────────────

    #[test]
    fn template_title_replacement() {
        let d = jiff::civil::date(2026, 1, 1);
        let result = expand_template_string("Hello {{title}}!", &d, "World").unwrap();
        assert_eq!(result, "Hello World!");
    }

    #[test]
    fn template_date_replacement() {
        let d = jiff::civil::date(2026, 3, 19);
        let result = expand_template_string("Date: {{date}}", &d, "").unwrap();
        assert_eq!(result, "Date: 2026-03-19");
    }

    #[test]
    fn template_date_with_custom_format() {
        let d = jiff::civil::date(2026, 12, 25);
        let result = expand_template_string("{{date:MMMM DD, YYYY}}", &d, "").unwrap();
        assert_eq!(result, "December 25, 2026");
    }

    #[test]
    fn template_time_has_hh_mm_pattern() {
        let d = jiff::civil::date(2026, 1, 1);
        let result = expand_template_string("Time: {{time}}", &d, "").unwrap();
        let time_part = result.strip_prefix("Time: ").unwrap();
        assert_eq!(time_part.len(), 5);
        assert_eq!(&time_part[2..3], ":");
    }

    #[test]
    fn template_custom_times_share_the_local_clock() {
        let date = jiff::civil::date(2024, 2, 29);
        let text = expand_template_string(
            concat!(
                "{{date}}|{{time}}|{{time:[100%] HH:mm:ss}}|{{time:YYYY-MM-DD}}",
                "|{{time:hh:mm A}}|{{time:hh:mm a}}",
            ),
            &date,
            "",
        )
        .unwrap();
        let fields: Vec<_> = text.split('|').collect();
        assert_eq!(fields[0], "2024-02-29");
        let time = jiff::civil::Time::strptime("100%% %H:%M:%S", fields[2]).unwrap();
        assert_eq!(fields[1], time.strftime("%H:%M").to_string());
        assert!(Date::strptime("%Y-%m-%d", fields[3]).is_ok());
        assert_eq!(fields[4], time.strftime("%I:%M %p").to_string());
        assert_eq!(fields[5], fields[4].to_ascii_lowercase());
    }

    #[test]
    fn template_combined_variables() {
        let d = jiff::civil::date(2026, 3, 19);
        let result = expand_template_string(
            "# {{title}}\nDate: {{date}}\n{{date:dddd, MMMM D}}",
            &d,
            "2026-03-19",
        )
        .unwrap();
        assert!(result.contains("# 2026-03-19"));
        assert!(result.contains("Date: 2026-03-19"));
        assert!(result.contains("Thursday, March 19"));
    }

    #[test]
    fn template_file_read() {
        let tmp = TempDir::new().unwrap();
        let tpl_dir = tmp.path().join("Templates");
        fs::create_dir_all(&tpl_dir).unwrap();
        fs::write(tpl_dir.join("Daily.md"), "# {{title}}\n{{date}}").unwrap();

        let d = jiff::civil::date(2026, 3, 19);
        let result =
            expand_template(tmp.path(), Path::new("Templates/Daily"), &d, "My Note").unwrap();
        assert!(result.contains("# My Note"));
        assert!(result.contains("2026-03-19"));
    }

    #[test]
    fn template_missing_file_returns_error() {
        let tmp = TempDir::new().unwrap();
        let d = jiff::civil::date(2026, 1, 1);
        let result = expand_template(tmp.path(), Path::new("nope"), &d, "");
        assert!(result.is_err());
    }

    // ── try_parse_date ─────────────────────────────────────────────────

    #[test]
    fn iso_week_names_sort_by_monday_across_year_boundaries() {
        let format = momentjs_to_strftime("GGGG-[W]WW");
        assert_eq!(
            try_parse_date("2020-W53", &format),
            Some(jiff::civil::date(2020, 12, 28))
        );
        assert_eq!(
            try_parse_date("2021-W01", &format),
            Some(jiff::civil::date(2021, 1, 4))
        );
        assert!(try_parse_date("2021-W53", &format).is_none());
    }

    #[test]
    fn short_years_and_names_preserve_calendar_aliases() {
        let parse =
            |pattern: &str, stem: &str| try_parse_date(stem, &momentjs_to_strftime(pattern));
        assert_eq!(parse("YY", "69"), Some(jiff::civil::date(2069, 1, 1)));
        assert_eq!(parse("YY", "70"), Some(jiff::civil::date(1970, 1, 1)));
        assert_eq!(
            parse("YY-[Q]Q", "70-Q2"),
            Some(jiff::civil::date(2070, 4, 1))
        );
        let named = "dddd, MMMM D, YYYY";
        assert_eq!(
            parse(named, "thu, MAR 19, 2026"),
            Some(jiff::civil::date(2026, 3, 19))
        );
        assert!(parse(named, "wed, MAR 19, 2026").is_none());
        assert_eq!(
            parse("[%q] YYYY [Q]Q", "%q 2026 Q3"),
            Some(jiff::civil::date(2026, 7, 1))
        );
    }

    #[test]
    fn listing_requires_consistent_calendar_and_week_fields() {
        for (pattern, valid, conflicting) in [
            ("YYYY/YYYY-MM-DD", "2021/2021-01-01", "2020/2021-01-01"),
            ("YY/YYYY-MM-DD", "21/2021-01-01", "20/2021-01-01"),
            ("MM/YYYY-MM-DD", "01/2021-01-01", "02/2021-01-01"),
            (
                "YYYY-MM-DD/GGGG-[W]WW-E",
                "2021-01-01/2020-W53-5",
                "2021-01-01/2021-W01-5",
            ),
            (
                "YYYY-MM/GGGG-[W]WW-E",
                "2021-01/2020-W53-5",
                "2020-12/2020-W53-5",
            ),
            ("YYYY-[Q]Q-DD", "2021-Q1-01", "2021-Q2-31"),
            ("YYYY-MM-DD HH A", "2021-01-01 18 PM", "2021-01-01 18 AM"),
            ("YYYY-MM-DD HH hh", "2021-01-01 18 06", "2021-01-01 18 07"),
            (
                "YYYY-MM-DD Z ZZ",
                "2021-01-01 +0300 +03:00",
                "2021-01-01 +0300 +04:00",
            ),
        ] {
            let format = momentjs_to_strftime(pattern);
            assert_eq!(
                try_parse_date(valid, &format),
                Some(jiff::civil::date(2021, 1, 1)),
                "{valid}"
            );
            assert!(
                try_parse_date(conflicting, &format).is_none(),
                "{conflicting}"
            );
        }
    }

    #[test]
    fn parse_quarter_date_standard() {
        let pattern = momentjs_to_strftime("YYYY-[Q]Q");
        assert_eq!(
            try_parse_date("2026-Q1", &pattern),
            Some(jiff::civil::date(2026, 1, 1))
        );
        assert_eq!(
            try_parse_date("2025-Q4", &pattern),
            Some(jiff::civil::date(2025, 10, 1))
        );
    }

    #[test]
    fn parse_quarter_date_invalid() {
        let pattern = momentjs_to_strftime("YYYY-[Q]Q");
        assert!(try_parse_date("2026-Q5", &pattern).is_none());
        assert!(try_parse_date("2026-Q0", &pattern).is_none());
        assert!(try_parse_date("not-a-date", &pattern).is_none());
    }

    #[test]
    fn percent_literals_survive_periodic_and_template_formats() {
        let date = jiff::civil::date(2026, 9, 8);
        assert_eq!(
            format_date(&date, "YYYY-MM-DD [100%]").unwrap(),
            "2026-09-08 100%"
        );
        assert_eq!(
            expand_template_string("{{date:[100%] YYYY}}", &date, "").unwrap(),
            "100% 2026"
        );
    }

    #[test]
    fn date_only_formats_return_errors_for_time_directives() {
        let date = jiff::civil::date(2026, 9, 8);
        assert!(matches!(
            format_date(&date, "YYYY-MM-DD HH:mm"),
            Err(VaultError::InvalidDateFormat { .. })
        ));
        assert!(expand_template_string("{{date:HH:mm}}", &date, "").is_err());
    }
}
