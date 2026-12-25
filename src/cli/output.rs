//! What the CLI prints: tables and usage/help text. Widths are counted in characters.

fn width(text: &str) -> usize {
    crate::text::len(text)
}

/// What a verb prints for a person, and what is left of it under `-q`.
pub enum Rendered {
    /// An acknowledgement: `-q` drops it.
    Secondary(String),
    Both {
        human: String,
        quiet: String,
    },
}

/// Columns padded to their widest cell and joined by two spaces; no trailing spaces.
pub fn table(rows: &[Vec<String>], headers: Option<&[&str]>) -> String {
    let mut all: Vec<Vec<String>> = headers.map(|headers| headers.iter().map(|cell| cell.to_string()).collect()).into_iter().collect();
    all.extend(rows.iter().cloned());
    let columns = all.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> =
        (0..columns).map(|column| all.iter().map(|row| row.get(column).map_or(0, |cell| width(cell))).max().unwrap_or(0)).collect();
    let line = |row: &Vec<String>| {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(column, cell)| {
                let padding = if column + 1 == columns { 0 } else { widths[column].saturating_sub(width(cell)) };
                format!("{cell}{}", " ".repeat(padding))
            })
            .collect();
        cells.join("  ").trim_end().to_string()
    };
    all.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// One verb as the usage screen and `for-you help <verb>` describe it.
pub struct CommandDoc {
    pub verb: &'static str,
    pub usage: &'static str,
    pub summary: &'static str,
    pub example: &'static str,
}

pub fn render_usage(commands: &[&CommandDoc]) -> String {
    let widest = commands.iter().map(|command| width(command.usage)).filter(|&w| w <= 48).max().unwrap_or(0);
    let rows: Vec<String> = commands
        .iter()
        .map(|command| {
            let pad = widest.saturating_sub(width(command.usage));
            format!("  {}{}  {}", command.usage, " ".repeat(pad), command.summary)
        })
        .collect();
    format!(
        "for-you — local-first decision-model triage hub

Usage:
  for-you [verb] [args] [flags]
  for-you help [command|exit-codes]

Commands:
{}

Common flags:
      --json               Emit API JSON
  -q, --quiet              Suppress secondary output
  -h, --help               Show command help
  -v, --version            Show version

Running `for-you` with no verb lists current urgent items (`for-you --refresh` forces a poll + rescore).
",
        rows.join("\n")
    )
}

pub fn render_command_help(command: &CommandDoc) -> String {
    format!("Usage: for-you {}\n\n{}\n\nExample: {}\n", command.usage, command.summary, command.example)
}

pub fn render_exit_codes(exit_codes: &[(i32, &str)]) -> String {
    let widest = exit_codes.iter().map(|(code, _)| code.to_string().len()).max().unwrap_or(0);
    let rows: Vec<String> = exit_codes.iter().map(|(code, meaning)| format!("  {code:>widest$}  {meaning}")).collect();
    format!("for-you exit codes\n\n{}\n", rows.join("\n"))
}
