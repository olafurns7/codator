use codator_cli::status_report::{elapsed, parse_time};
use codator_core::quota::duration_text;
use codator_core::status::{StatusAccount, StatusProvider, StatusWindow};
use codator_provider_claude as claude;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Write};
use std::os::fd::BorrowedFd;
use std::time::SystemTime;

const BOLD: &str = "1";
const DIM: &str = "2";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";

pub fn color_enabled(out: BorrowedFd<'_>, no_color: Option<&OsStr>, term: Option<&OsStr>) -> bool {
    no_color.is_none_or(OsStr::is_empty)
        && term.is_none_or(|value| value != "dumb")
        && rustix::fs::fstat(out).is_ok_and(|stat| {
            rustix::fs::FileType::from_raw_mode(stat.st_mode)
                == rustix::fs::FileType::CharacterDevice
        })
}

#[derive(Default)]
struct Cell(Vec<(String, &'static str)>);

impl Cell {
    fn new(text: impl Into<String>, style: &'static str) -> Self {
        Self(vec![(text.into(), style)])
    }

    fn width(&self) -> usize {
        self.0.iter().map(|(text, _)| text.chars().count()).sum()
    }

    fn push(&mut self, text: impl Into<String>, style: &'static str) {
        self.0.push((text.into(), style));
    }

    fn paint(self, color: bool) -> String {
        let mut line = String::new();
        for (text, style) in self.0 {
            if color && !style.is_empty() && !text.is_empty() {
                line.push_str(&format!("\x1b[{style}m{text}\x1b[0m"));
            } else {
                line.push_str(&text);
            }
        }
        line
    }
}

#[derive(Clone, Copy)]
enum Column<'a> {
    Name,
    Email,
    Window(usize, &'a str),
    Login,
    Credits,
    Resets,
}

impl Column<'_> {
    fn header(self) -> String {
        match self {
            Self::Name => "ACCOUNT".into(),
            Self::Email => "EMAIL".into(),
            Self::Window(_, label) => window_header(label),
            Self::Login => "LOGIN".into(),
            Self::Credits => "CREDITS".into(),
            Self::Resets => "RST".into(),
        }
    }

    fn cell(self, row: &StatusAccount, now: SystemTime) -> Cell {
        match self {
            Self::Name => {
                let (glyph, style) = match row.state {
                    "available" if row.on_credits => ("●", YELLOW),
                    "available" => ("●", GREEN),
                    "exhausted" => ("○", RED),
                    "busy" => ("◐", YELLOW),
                    _ => ("○", DIM),
                };
                let mut cell = Cell::new(glyph, style);
                cell.push(format!(" {}", row.account), "");
                cell
            }
            Self::Email => Cell::new(row.email.as_deref().unwrap_or_default(), ""),
            Self::Window(index, label) => {
                if let Some(word) = placeholder(row) {
                    return if index == 0 {
                        Cell::new(word, DIM)
                    } else {
                        Cell::default()
                    };
                }
                row.windows
                    .iter()
                    .find(|window| window.label == label)
                    .map_or_else(|| Cell::new("—", DIM), |window| window_cell(window, now))
            }
            Self::Login => {
                let Some(expires) = row.login_expires_at.as_deref().and_then(parse_time) else {
                    return Cell::default();
                };
                let remaining = elapsed(expires, now);
                let millis = remaining.as_millis();
                if millis == 0 {
                    return Cell::new("expired", RED);
                }
                let days = millis.div_ceil(86_400_000);
                let (_, warn) = claude::login_expiry_text(expires, now);
                Cell::new(format!("{days}d"), if warn { YELLOW } else { "" })
            }
            Self::Credits => Cell::new(row.credits_balance.as_deref().unwrap_or_default(), ""),
            Self::Resets if row.reset_credits > 0 => Cell::new(row.reset_credits.to_string(), ""),
            Self::Resets => Cell::default(),
        }
    }

    fn right(self) -> bool {
        matches!(self, Self::Credits | Self::Resets)
    }
}

pub fn render_panel(
    out: &mut dyn Write,
    provider: &StatusProvider,
    rows: &[StatusAccount],
    color: bool,
    now: SystemTime,
) -> io::Result<()> {
    let mut title = provider.provider.to_owned();
    if let Some(oldest) = rows
        .iter()
        .filter_map(|row| row.observed_at.as_deref().and_then(parse_time))
        .min()
    {
        title.push_str(&format!(
            " · observed {} ago",
            duration_text(elapsed(now, oldest))
        ));
    }

    let mut body = Vec::new();
    if let Some(error) = &provider.error {
        body.push(Cell::new(format!("unavailable ({error})"), DIM));
    } else if provider.status == "no_accounts" {
        body.push(Cell::new("no accounts enrolled", DIM));
    }
    if !rows.is_empty() {
        let columns = columns(rows);
        let header: Vec<_> = columns
            .iter()
            .map(|column| Cell::new(column.header(), BOLD))
            .collect();
        let data: Vec<Vec<Cell>> = rows
            .iter()
            .map(|row| columns.iter().map(|column| column.cell(row, now)).collect())
            .collect();
        let mut widths: Vec<_> = header.iter().map(Cell::width).collect();
        for cells in &data {
            for (width, cell) in widths.iter_mut().zip(cells) {
                *width = (*width).max(cell.width());
            }
        }
        let join = |cells: Vec<Cell>| {
            let mut line = Cell::default();
            for (index, (cell, (column, width))) in cells
                .into_iter()
                .zip(columns.iter().zip(&widths))
                .enumerate()
            {
                if index > 0 {
                    line.push("  ", "");
                }
                let pad = " ".repeat(width - cell.width());
                if column.right() {
                    line.push(pad, "");
                    line.0.extend(cell.0);
                } else {
                    line.0.extend(cell.0);
                    line.push(pad, "");
                }
            }
            line
        };
        body.push(join(header));
        for (row, cells) in rows.iter().zip(data) {
            body.push(join(cells));
            for note in notes(row, now) {
                body.push(Cell::new(format!("  {note}"), DIM));
            }
        }
    }

    let title_width = title.chars().count();
    let inner = body
        .iter()
        .map(|line| line.width() + 2)
        .max()
        .unwrap_or(0)
        .max(title_width + 4);
    let mut top = Cell::new("╭─ ", DIM);
    top.push(title, "");
    top.push(format!(" {}╮", "─".repeat(inner - title_width - 3)), DIM);
    writeln!(out, "{}", top.paint(color))?;
    for line in body {
        let padding = " ".repeat(inner - line.width() - 1);
        let mut framed = Cell::new("│", DIM);
        framed.push(" ", "");
        framed.0.extend(line.0);
        framed.push(padding, "");
        framed.push("│", DIM);
        writeln!(out, "{}", framed.paint(color))?;
    }
    writeln!(
        out,
        "{}",
        Cell::new(format!("╰{}╯", "─".repeat(inner)), DIM).paint(color)
    )
}

fn columns(rows: &[StatusAccount]) -> Vec<Column<'_>> {
    let mut columns = vec![Column::Name];
    if rows.iter().any(|row| row.email.is_some()) {
        columns.push(Column::Email);
    }
    let mut seen = HashSet::new();
    let mut labels: Vec<_> = rows
        .iter()
        .flat_map(|row| &row.windows)
        .map(|w| w.label.as_str())
        .filter(|label| seen.insert(*label))
        .collect();
    if labels.is_empty() && rows.iter().any(|row| placeholder(row).is_some()) {
        labels.push("");
    }
    columns.extend(
        labels
            .into_iter()
            .enumerate()
            .map(|(index, label)| Column::Window(index, label)),
    );
    if rows.iter().any(|row| row.login_expires_at.is_some()) {
        columns.push(Column::Login);
    }
    if rows.iter().any(|row| row.credits_balance.is_some()) {
        columns.push(Column::Credits);
    }
    if rows.iter().any(|row| row.reset_credits > 0) {
        columns.push(Column::Resets);
    }
    columns
}

fn window_header(label: &str) -> String {
    match label {
        "Weekly limit" | "Weekly (all models)" => "WEEKLY".into(),
        "Current session" => "SESSION".into(),
        "5-hour limit" => "5H".into(),
        _ => label
            .strip_prefix("Weekly (")
            .and_then(|label| label.strip_suffix(')'))
            .unwrap_or(label)
            .to_uppercase(),
    }
}

fn state_word(row: &StatusAccount) -> Option<&'static str> {
    match row.state {
        "busy" => Some("busy"),
        "unknown" => Some("unknown"),
        "ineligible" => Some("skipped"),
        _ if row.on_credits => Some("on credits"),
        _ => None,
    }
}

fn has_windows(row: &StatusAccount) -> bool {
    row.windows.iter().any(|window| remaining(window).is_some())
}

fn placeholder(row: &StatusAccount) -> Option<&'static str> {
    (!has_windows(row)).then(|| state_word(row)).flatten()
}

fn remaining(window: &StatusWindow) -> Option<f64> {
    window
        .remaining_percent
        .filter(|_| window.unavailable.is_none())
        .map(|value| value.clamp(0.0, 100.0))
}

fn window_reset(window: &StatusWindow, now: SystemTime) -> Option<String> {
    let reset = window.resets_at.as_deref().and_then(parse_time)?;
    (reset > now).then(|| duration_text(elapsed(reset, now)))
}

fn window_cell(window: &StatusWindow, now: SystemTime) -> Cell {
    let Some(remaining) = remaining(window) else {
        return Cell::new("—", DIM);
    };
    let style = if remaining < 20.0 {
        RED
    } else if remaining <= 50.0 {
        YELLOW
    } else {
        GREEN
    };
    let mut cell = Cell::new(
        format!("{} {:3.0}%", bar(remaining), remaining.round()),
        style,
    );
    if let Some(reset) = window_reset(window, now) {
        cell.push(format!(" {reset}"), "");
    }
    cell
}

fn bar(remaining: f64) -> String {
    let eighths = (remaining * 80.0 / 100.0) as usize;
    let (full, part) = (eighths / 8, eighths % 8);
    let mut bar = "█".repeat(full);
    if part > 0 {
        bar.push(['▏', '▎', '▍', '▌', '▋', '▊', '▉'][part - 1]);
    }
    bar.push_str(&"░".repeat(10 - full - usize::from(part > 0)));
    bar
}

fn notes(row: &StatusAccount, now: SystemTime) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(reason) = &row.reason
        && !(row.state == "exhausted"
            && reason.starts_with("all applicable usage headroom is exhausted"))
    {
        notes.push(reason.clone());
    }
    if let Some(word) = state_word(row)
        && has_windows(row)
    {
        notes.push(word.into());
    }
    if let Some(reason) = &row.unavailable {
        notes.push(format!("usage unavailable ({reason})"));
    }
    if let Some(expires) = row.login_expires_at.as_deref().and_then(parse_time) {
        let (text, warn) = claude::login_expiry_text(expires, now);
        if warn {
            notes.push(format!("{text}; run: codator login claude {}", row.account));
        }
    }
    let mut seen = HashSet::new();
    for window in &row.windows {
        if let Some(reason) = &window.unavailable
            && reason != "not reported"
        {
            notes.push(format!("{}: unavailable ({reason})", window.label));
        }
        if !seen.insert(&window.label)
            && let Some(remaining) = remaining(window)
        {
            let mut note = format!(
                "{}: {:.0}% remaining",
                window_header(&window.label),
                remaining.round()
            );
            if let Some(reset) = window_reset(window, now) {
                note.push_str(&format!(", resets in {reset}"));
            }
            notes.push(note);
        }
    }
    for denial in &row.known_exhausted {
        if let (Some(until), Some(observed)) =
            (parse_time(&denial.until), parse_time(&denial.observed_at))
        {
            notes.push(format!(
                "known exhausted: {} for {} (observed {} ago)",
                denial.scope,
                duration_text(elapsed(until, now)),
                duration_text(elapsed(now, observed)),
            ));
        }
    }
    if row.unavailable.is_some()
        && let Some(next) = &row.next_probe_at
        && let Some(at) = parse_time(next).filter(|at| *at > now)
        && !notes.iter().any(|note| note.contains(next))
    {
        notes.push(format!(
            "probe cooldown for {}",
            duration_text(elapsed(at, now))
        ));
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use codator_cli::status_report::{empty_row, timestamp};
    use codator_core::account::Provider;
    use codator_core::status::StatusKnownExhausted;
    use std::fs::File;
    use std::os::fd::AsFd;
    use std::time::Duration;

    fn window(label: &str, remaining: Option<f64>, reset: Option<SystemTime>) -> StatusWindow {
        StatusWindow {
            label: label.into(),
            remaining_percent: remaining,
            used_percent: remaining.map(|value| 100.0 - value),
            exhausted: remaining == Some(0.0),
            resets_at: reset.map(timestamp),
            unavailable: None,
            stale_display: false,
            reset_for_state: reset,
            claude_scope: String::new(),
        }
    }

    fn panel(rows: &[StatusAccount], color: bool, now: SystemTime) -> String {
        let mut out = Vec::new();
        let provider = StatusProvider {
            provider: rows[0].provider,
            status: "ok",
            error: None,
        };
        render_panel(&mut out, &provider, rows, color, now).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn assert_aligned(panel: &str) {
        let mut lines = panel.lines();
        let top = lines.next().unwrap();
        let bottom = lines.next_back().unwrap();
        assert!(top.starts_with("╭─ ") && top.ends_with('╮'));
        assert!(bottom.starts_with('╰') && bottom.ends_with('╯'));
        let width = top.chars().count();
        assert_eq!(width, bottom.chars().count());
        for line in lines {
            assert!(line.starts_with('│') && line.ends_with('│'));
            assert_eq!(line.chars().count(), width, "{panel}");
        }
    }

    #[test]
    fn codex_table_matches_go_layout_and_omits_empty_columns() {
        let now = parse_time("2026-09-25T12:00:00Z").unwrap();
        let reset = now + Duration::from_secs((6 * 24 + 21) * 3600);
        let rows: Vec<_> = [
            ("codex1", Some("a@example.com"), "41366.80", 0, 100.0),
            ("codex2", Some("bb@example.com"), "2974.40", 0, 85.0),
            ("codex3", None, "unlimited", 1, 53.0),
        ]
        .into_iter()
        .map(|(name, email, credits, resets, remaining)| {
            let mut row = empty_row(Provider::Codex, name.into(), None);
            row.state = "available";
            row.email = email.map(str::to_owned);
            row.credits_balance = Some(credits.into());
            row.reset_credits = resets;
            row.windows = vec![window("Weekly limit", Some(remaining), Some(reset))];
            row
        })
        .collect();
        let got = panel(&rows, false, now);
        let want = concat!(
            "╭─ codex ──────────────────────────────────────────────────────────╮\n",
            "│ ACCOUNT   EMAIL           WEEKLY                    CREDITS  RST │\n",
            "│ ● codex1  a@example.com   ██████████ 100% 6d 21h   41366.80      │\n",
            "│ ● codex2  bb@example.com  ████████▌░  85% 6d 21h    2974.40      │\n",
            "│ ● codex3                  █████▎░░░░  53% 6d 21h  unlimited    1 │\n",
            "╰──────────────────────────────────────────────────────────────────╯\n",
        );
        assert_eq!(got, want);
        assert_aligned(&got);
        let empty = panel(
            &[empty_row(Provider::Codex, "work".into(), None)],
            false,
            now,
        );
        assert_aligned(&empty);
        for omitted in ["EMAIL", "CREDITS", "RST"] {
            assert!(!empty.contains(omitted), "{empty}");
        }
    }

    #[test]
    fn window_headers_and_bars() {
        for (label, want) in [
            ("Weekly limit", "WEEKLY"),
            ("Weekly (all models)", "WEEKLY"),
            ("Current session", "SESSION"),
            ("5-hour limit", "5H"),
            ("Weekly (Fable)", "FABLE"),
            ("Weekly (Opus #2)", "OPUS #2"),
            ("Weekly (OAuth apps)", "OAUTH APPS"),
            (
                "GPT-5.3-Codex-Spark 5-hour limit",
                "GPT-5.3-CODEX-SPARK 5-HOUR LIMIT",
            ),
            ("Weekly (other reported model 1)", "OTHER REPORTED MODEL 1"),
            ("2-day limit", "2-DAY LIMIT"),
            (
                "Weekly (Sonnet) and something else",
                "WEEKLY (SONNET) AND SOMETHING ELSE",
            ),
        ] {
            assert_eq!(window_header(label), want);
        }
        for (remaining, want) in [
            (0.0, "░░░░░░░░░░"),
            (47.0, "████▋░░░░░"),
            (85.0, "████████▌░"),
            (100.0, "██████████"),
        ] {
            assert_eq!(bar(remaining), want);
        }
    }

    #[test]
    fn dots_placeholders_and_color() {
        let now = SystemTime::now();
        for (state, credits, windows, glyph, style, note) in [
            ("available", false, true, "●", GREEN, ""),
            ("available", true, true, "●", YELLOW, "on credits"),
            ("available", true, false, "●", YELLOW, "on credits"),
            ("exhausted", false, true, "○", RED, ""),
            ("busy", false, false, "◐", YELLOW, "busy"),
            ("unknown", false, true, "○", DIM, "unknown"),
            ("unknown", false, false, "○", DIM, "unknown"),
            ("ineligible", false, false, "○", DIM, "skipped"),
        ] {
            let mut row = empty_row(Provider::Codex, "work".into(), None);
            row.state = state;
            row.on_credits = credits;
            if windows {
                row.windows.push(window("Weekly limit", Some(10.0), None));
            }
            let plain = panel(std::slice::from_ref(&row), false, now);
            let colored = panel(&[row], true, now);
            assert!(plain.contains(&format!("{glyph} work")));
            assert!(colored.contains(&format!("\x1b[{style}m{glyph}\x1b[0m work")));
            if windows {
                assert!(colored.contains("\x1b[31m█░░░░░░░░░  10%\x1b[0m"));
            }
            assert!(plain.contains(note));
            assert!(!plain.contains("STATE") && !plain.contains("—") && !plain.contains('\x1b'));
            assert_aligned(&plain);
            let without_ansi = [BOLD, DIM, RED, GREEN, YELLOW, "0"]
                .iter()
                .fold(colored, |text, style| {
                    text.replace(&format!("\x1b[{style}m"), "")
                });
            assert_eq!(plain, without_ansi);
        }
        let null = File::open("/dev/null").unwrap();
        let plain = tempfile::tempfile().unwrap();
        assert!(color_enabled(null.as_fd(), None, Some("xterm".as_ref())));
        assert!(!color_enabled(null.as_fd(), Some("1".as_ref()), None));
        assert!(!color_enabled(null.as_fd(), None, Some("dumb".as_ref())));
        assert!(!color_enabled(plain.as_fd(), None, None));
    }

    #[test]
    fn rows_keep_duplicate_windows_reasons_denials_and_cooldowns() {
        let now = parse_time("2026-09-25T12:00:00Z").unwrap();
        let mut codex = empty_row(Provider::Codex, "work".into(), None);
        codex.state = "exhausted";
        codex.reason = Some("spend control is reached".into());
        codex.windows = vec![
            window(
                "Usage limit",
                Some(0.0),
                Some(now + Duration::from_secs(5 * 3600)),
            ),
            window(
                "Usage limit",
                Some(20.0),
                Some(now + Duration::from_secs(48 * 3600)),
            ),
        ];
        let rendered = panel(&[codex], false, now);
        assert_aligned(&rendered);
        for note in [
            "spend control is reached",
            "░░░░░░░░░░   0% 5h 0m",
            "USAGE LIMIT: 20% remaining, resets in 2d 0h",
        ] {
            assert!(rendered.contains(note), "{rendered}");
        }

        let mut claude = empty_row(Provider::Claude, "max".into(), None);
        claude.state = "exhausted";
        let observed = timestamp(now - Duration::from_secs(600));
        claude.observed_at = Some(observed.clone());
        claude.next_probe_at = Some(timestamp(now + Duration::from_secs(180)));
        claude.unavailable = Some("snapshot is stale".into());
        let next = claude.next_probe_at.as_deref().unwrap();
        claude.reason = Some(format!(
            "all applicable usage headroom is exhausted; {}{next}",
            codator_cli::selection::CLAUDE_RETRY_PREFIX
        ));
        claude.windows = vec![
            window("Weekly (Fable)", None, None),
            window("Current session", None, None),
        ];
        claude.windows[0].unavailable = Some("malformed utilization".into());
        claude.windows[1].unavailable = Some("not reported".into());
        claude.known_exhausted = vec![StatusKnownExhausted {
            scope: "Weekly (Fable)".into(),
            until: timestamp(now + Duration::from_secs(7200)),
            observed_at: observed,
            until_for_state: None,
            claude_scope: "Fable".into(),
        }];
        let rendered = panel(std::slice::from_ref(&claude), false, now);
        assert_aligned(&rendered);
        for note in [
            "claude · observed 10m ago",
            "usage unavailable (snapshot is stale)",
            "Weekly (Fable): unavailable (malformed utilization)",
            "known exhausted: Weekly (Fable) for 2h 0m (observed 10m ago)",
            "probe cooldown for 3m",
        ] {
            assert!(rendered.contains(note), "{rendered}");
        }
        assert!(!rendered.contains("not reported") && !rendered.contains("headroom"));
        claude.state = "unknown";
        claude.reason = Some(format!(
            "{}{}",
            codator_cli::selection::CLAUDE_RETRY_PREFIX,
            claude.next_probe_at.as_deref().unwrap()
        ));
        let rendered = panel(&[claude], false, now);
        assert!(
            rendered.contains(codator_cli::selection::CLAUDE_RETRY_PREFIX)
                && !rendered.contains("probe cooldown")
        );
    }

    #[test]
    fn agy_panel_shows_fixed_labels_staleness_and_unavailable() {
        use codator_core::agy::{self, Cache, decode};
        use codator_core::process::Bounded;
        let now = parse_time("2026-12-09T11:02:00Z").unwrap();
        let reply = r#"{"status":"OK","response":"MARK-t","command":{"data":{"groups":[
            {"name":"Gemini MARK-t","buckets":[
                {"name":"Weekly MARK-t","remaining_fraction":0.4,"reset_time":"2026-12-12T11:00:00Z"},
                {"name":"5h MARK-t","remaining_fraction":0,"reset_time":"2026-12-09T13:00:00Z"}]},
            {"name":"Claude MARK-t","buckets":[{"name":"MARK-t","remaining_fraction":1}]}]}}}"#;
        let read = |cache: &mut Cache, stdout: &str, at| {
            let (outcome, check) = decode(&Bounded::Exited {
                code: Some(0),
                stdout: stdout.into(),
                stderr: b"MARK-t".to_vec(),
            });
            cache.record(outcome, check, at);
        };
        let mut cache = Cache::default();
        read(&mut cache, reply, now - Duration::from_secs(120));
        let render = |provider: &StatusProvider, rows: &[StatusAccount]| {
            let mut out = Vec::new();
            render_panel(&mut out, provider, rows, false, now).unwrap();
            String::from_utf8(out).unwrap()
        };
        let ok = agy::provider("ok", None);
        let current = render(&ok, &cache.rows(now, ""));
        let stale = {
            read(&mut cache, "not json", now);
            render(&ok, &cache.rows(now, ""))
        };
        let unavailable = render(
            &agy::provider("unavailable", Some("codatord unavailable")),
            &[],
        );
        for (panel, texts) in [
            (
                &current,
                [
                    "agy · observed 2m ago",
                    "WEEKLY",
                    "5H",
                    "LIMIT-1",
                    "○ gemini",
                ],
            ),
            (
                &current,
                ["● partner", " 40% 2d 23h", "  0% 1h 58m", "100%", "—"],
            ),
            (
                &stale,
                [
                    "observed 2m ago",
                    "○ gemini",
                    "unknown",
                    "stale since 11:02Z",
                    "partner",
                ],
            ),
        ] {
            for text in texts {
                assert!(panel.contains(text), "{text} not in\n{panel}");
            }
        }
        assert!(unavailable.contains("│ unavailable (codatord unavailable) │"));
        for panel in [&current, &stale, &unavailable] {
            assert_aligned(panel);
            assert!(
                !panel.contains("MARK") && !panel.contains("Gemini"),
                "{panel}"
            );
        }
        assert!(!stale.contains('%'), "{stale}");
    }

    #[test]
    fn renders_missing_and_unavailable_providers() {
        let mut out = Vec::new();
        for (provider, status, error) in [
            ("codex", "no_accounts", None),
            (
                "claude",
                "unavailable",
                Some("unsafe provider store".into()),
            ),
        ] {
            render_panel(
                &mut out,
                &StatusProvider {
                    provider,
                    status,
                    error,
                },
                &[],
                false,
                SystemTime::now(),
            )
            .unwrap();
        }
        let got = String::from_utf8(out).unwrap();
        assert!(got.contains("│ no accounts enrolled │"));
        assert!(got.contains("│ unavailable (unsafe provider store) │"));
        for panel in got.split_inclusive("╯\n") {
            assert_aligned(panel);
        }
    }
}
