//! The `for-you` command line's argument parser: strict, with bare words
//! allowed anywhere. `--name`, `--name=value` or `--name value`, the short
//! `-h`, `-q`, `-v` (plus `-n` for `--limit` when valid), and `--` before words
//! that start with a dash.
use super::CliError;

/// The flags every verb takes.
pub(crate) const COMMON: [&str; 4] = ["help", "json", "quiet", "version"];
const SHORT: [(&str, &str); 3] = [("-h", "help"), ("-q", "quiet"), ("-v", "version")];

/// Bounded Levenshtein edit distance for self-healing command/flag suggestions.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn flag_replacement(verb: &str, name: &str) -> Option<&'static str> {
    match (verb, name) {
        ("setup", "remove-decision") => Some("for-you setup --decision remove"),
        ("setup", "update-decision") => Some("for-you setup --decision update"),
        _ => None,
    }
}

fn suggest_flag(name: &str, verb: &str, boolean: &[&'static str], value: &[&'static str]) -> Option<&'static str> {
    let all = || COMMON.iter().chain(boolean.iter()).chain(value.iter()).copied();
    let mapped = match (verb, name) {
        ("setup", "dry-run" | "preview") => Some("plan"),
        ("list" | "inbox", "max" | "count" | "top" | "n") => Some("limit"),
        ("list", "force" | "sync" | "reload") => Some("refresh"),
        ("done" | "snooze" | "dismiss", "revert" | "restore") => Some("undo"),
        _ => None,
    };
    if let Some(m) = mapped
        && all().any(|k| k == m)
    {
        return all().find(|k| *k == m);
    }
    all()
        .filter_map(|cand| {
            let d = edit_distance(name, cand);
            (d <= 2).then_some((d, cand))
        })
        .min_by_key(|(d, _)| *d)
        .map(|(_, cand)| cand)
}

/// What a command line held: the bare words in order, and each flag given
/// with its value when it takes one (the last one given wins).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ParsedArgs {
    pub positionals: Vec<String>,
    /// Index into `positionals` where a `--` separator occurred (if any).
    pub dash_dash_at: Option<usize>,
    pub flags: Vec<(&'static str, Option<String>)>,
}

impl ParsedArgs {
    /// True when the flag `name` was given.
    pub fn boolean(&self, name: &str) -> bool {
        self.flags.iter().any(|(key, _)| *key == name)
    }

    /// The whole number the value flag `name` was given, when it was given.
    pub fn number(&self, name: &str) -> Result<Option<u64>, CliError> {
        let given = self.flags.iter().rev().find(|(key, _)| *key == name).and_then(|(_, value)| value.as_deref());
        given.map(|value| value.parse().map_err(|_| CliError::usage(format!("--{name} must be a whole number (e.g. --{name} 20).")))).transpose()
    }

    /// The last string value given for `name`, when it was given.
    pub fn string(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(key, _)| *key == name).and_then(|(_, value)| value.as_deref())
    }

    /// Every string value given for `name`, in command-line order.
    pub fn strings(&self, name: &str) -> Vec<&str> {
        self.flags.iter().filter(|(key, _)| *key == name).filter_map(|(_, value)| value.as_deref()).collect()
    }
}

/// `argv` over the common flags, the `boolean` ones and the `value` ones; anything else is a usage error.
pub(crate) fn parse_args(argv: &[String], verb: &str, boolean: &[&'static str], value: &[&'static str]) -> Result<ParsedArgs, CliError> {
    let mut parsed = ParsedArgs::default();
    let mut words = argv.iter();
    let allow_short_limit = value.contains(&"limit");
    while let Some(word) = words.next() {
        if word == "--" {
            parsed.dash_dash_at = Some(parsed.positionals.len());
            parsed.positionals.extend(words.cloned());
            break;
        }
        let (name, inline) = match (word.strip_prefix("--"), SHORT.iter().find(|(short, _)| short == word)) {
            (Some(long), _) => long.split_once('=').map_or((long, None), |(name, value)| (name, Some(value))),
            (None, Some((_, long))) => (*long, None),
            (None, None) if allow_short_limit && word == "-n" => ("limit", None),
            // A lone dash is a word: `say -` reads stdin.
            (None, None) if word.starts_with('-') && word.len() > 1 => {
                return Err(CliError::usage(format!("Unknown option '{word}' for `for-you {verb}`. Try: for-you {verb} --help")));
            }
            (None, None) => {
                parsed.positionals.push(word.clone());
                continue;
            }
        };
        let known = |names: &[&'static str]| names.iter().copied().find(|known| *known == name);
        if let Some(name) = known(&COMMON).or_else(|| known(boolean)) {
            if inline.is_some() {
                return Err(CliError::usage(format!("--{name} takes no value. Try: for-you {verb} --help")));
            }
            parsed.flags.push((name, None));
        } else if let Some(name) = known(value) {
            match inline.map(str::to_string).or_else(|| words.next().cloned()).filter(|value| !value.is_empty()) {
                Some(value) => parsed.flags.push((name, Some(value))),
                None => return Err(CliError::usage(format!("--{name} needs a value. Try: for-you {verb} --help"))),
            }
        } else if let Some(cmd) = flag_replacement(verb, name) {
            return Err(CliError::usage(format!("Unknown option '--{name}' for `for-you {verb}`. Try: {cmd}")));
        } else {
            let hint = match suggest_flag(name, verb, boolean, value) {
                Some(closest) => format!("Did you mean '--{closest}'? Try: for-you {verb} --help"),
                None => format!("Try: for-you {verb} --help"),
            };
            return Err(CliError::usage(format!("Unknown option '--{name}' for `for-you {verb}`. {hint}")));
        }
    }
    Ok(parsed)
}
