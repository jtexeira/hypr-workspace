//! TOML config: monitor aliases, groups and settings, parsed into raw serde
//! structs and then validated into [`Config`], collecting every error.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use toml::Spanned;

use crate::model::Transform;
use crate::scale;

/// How an alias matches a head key (`make model serial`).
#[derive(Debug, Clone)]
pub enum Pattern {
    /// The key must equal this string.
    Exact(String),
    /// `source` as written; `re` is compiled as `^(?:source)$` (plus a
    /// newline before `)$` when the source ends in a `(?x)` comment), so it
    /// always matches the whole key. `min_len` is the regex's minimum match
    /// length in bytes, used for ranking.
    Regex {
        source: String,
        re: regex::Regex,
        min_len: usize,
    },
}

impl Pattern {
    pub fn matches(&self, key: &str) -> bool {
        match self {
            Pattern::Exact(s) => s == key,
            Pattern::Regex { re, .. } => re.is_match(key),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Alias {
    pub pattern: Pattern,
    /// Treat a head this alias matches as the built-in panel.
    pub internal: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeSpec {
    Preferred,
    Exact {
        width: i32,
        height: i32,
        refresh_mhz: Option<i32>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutputCfg {
    /// Alias name from `[monitors]`.
    pub monitor: String,
    pub enabled: bool,
    pub mode: ModeSpec,
    pub position: (i32, i32),
    pub scale: f64,
    pub transform: Transform,
    /// Listed workspaces; the first is the monitor's default.
    pub workspaces: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    pub outputs: Vec<OutputCfg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub debounce_ms: u64,
    pub verify_timeout_ms: u64,
    pub ready_timeout_ms: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            debounce_ms: 1000,
            verify_timeout_ms: 2000,
            ready_timeout_ms: 2000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub monitors: BTreeMap<String, Alias>,
    pub groups: Vec<Group>,
    pub settings: Settings,
}

/// One config problem. Displays as `path:line: message`, leaving out the
/// parts that are not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub path: Option<PathBuf>,
    pub line: Option<usize>,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.path, self.line) {
            (Some(p), Some(l)) => write!(f, "{}:{}: {}", p.display(), l, self.message),
            (Some(p), None) => write!(f, "{}: {}", p.display(), self.message),
            (None, Some(l)) => write!(f, "line {}: {}", l, self.message),
            (None, None) => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for ConfigError {}

/// `$XDG_CONFIG_HOME/workspace-rs/config.toml`, or
/// `~/.config/workspace-rs/config.toml` when `XDG_CONFIG_HOME` is unset,
/// empty or not absolute.
pub fn default_path() -> PathBuf {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if Path::new(&dir).is_absolute() => PathBuf::from(dir),
        _ => std::env::home_dir().unwrap_or_default().join(".config"),
    };
    base.join("workspace-rs").join("config.toml")
}

/// Reads and parses `path`; every error carries the path.
pub fn load(path: &Path) -> Result<Config, Vec<ConfigError>> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        vec![ConfigError {
            path: Some(path.to_path_buf()),
            line: None,
            message: format!("cannot read config: {e}"),
        }]
    })?;
    parse(&text).map_err(|mut errs| {
        for e in &mut errs {
            e.path = Some(path.to_path_buf());
        }
        errs
    })
}

/// Parses and validates config text. A TOML or type error stops at that
/// error; semantic errors are all collected, sorted by line.
pub fn parse(text: &str) -> Result<Config, Vec<ConfigError>> {
    let lines = Lines(text);
    let raw: RawConfig = toml::from_str(text).map_err(|e| {
        vec![ConfigError {
            path: None,
            line: e.span().map(|s| lines.at(s.start)),
            message: one_line(e.message()),
        }]
    })?;
    validate(raw, &lines)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    monitors: BTreeMap<String, Spanned<RawAlias>>,
    #[serde(default)]
    group: Vec<RawGroup>,
    #[serde(default)]
    settings: Settings,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGroup {
    name: Spanned<String>,
    #[serde(default)]
    output: Vec<RawOutput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOutput {
    monitor: Spanned<String>,
    #[serde(default = "default_enabled")]
    enabled: bool,
    mode: Option<Spanned<String>>,
    position: Option<Spanned<Vec<i32>>>,
    scale: Option<Spanned<f64>>,
    transform: Option<Spanned<toml::Value>>,
    workspaces: Option<Spanned<Vec<u32>>>,
}

fn default_enabled() -> bool {
    true
}

/// A `[monitors]` value before validation. Read by a hand-written visitor
/// so the spans of a table's values (`regex` in particular) survive; serde's
/// untagged enums would buffer the content and drop them.
enum RawAlias {
    Plain(String),
    Table(BTreeMap<String, Spanned<toml::Value>>),
    /// Any other TOML type, named for the error message.
    Other(&'static str),
}

impl<'de> Deserialize<'de> for RawAlias {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = RawAlias;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string or a table")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<RawAlias, E> {
                Ok(RawAlias::Plain(v.to_owned()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<RawAlias, E> {
                Ok(RawAlias::Plain(v))
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<RawAlias, E> {
                Ok(RawAlias::Other("a boolean"))
            }
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<RawAlias, E> {
                Ok(RawAlias::Other("an integer"))
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<RawAlias, E> {
                Ok(RawAlias::Other("an integer"))
            }
            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<RawAlias, E> {
                Ok(RawAlias::Other("a float"))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<RawAlias, A::Error> {
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(RawAlias::Other("an array"))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<RawAlias, A::Error> {
                let entries = BTreeMap::<String, Spanned<toml::Value>>::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                Ok(RawAlias::Table(entries))
            }
        }
        d.deserialize_any(V)
    }
}

/// Byte offset → 1-based line number.
struct Lines<'a>(&'a str);

impl Lines<'_> {
    fn at(&self, offset: usize) -> usize {
        let end = offset.min(self.0.len());
        self.0.as_bytes()[..end]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
            + 1
    }
}

fn err(line: usize, message: String) -> ConfigError {
    ConfigError {
        path: None,
        line: Some(line),
        message: one_line(&message),
    }
}

/// Joins a possibly multi-line message (a regex error, a name or regex with
/// an embedded newline) into one line, so `path:line: message` holds.
fn one_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn validate(raw: RawConfig, lines: &Lines) -> Result<Config, Vec<ConfigError>> {
    let mut errors = Vec::new();

    // Every alias name counts as defined, even one with an error, so its
    // users do not also get an "unknown alias" error.
    let defined: BTreeSet<String> = raw.monitors.keys().cloned().collect();
    let mut monitors = BTreeMap::new();
    for (name, value) in &raw.monitors {
        match alias_from_raw(name, value, lines) {
            Ok(alias) => {
                monitors.insert(name.clone(), alias);
            }
            Err(e) => errors.push(e),
        }
    }

    let mut groups = Vec::new();
    let mut names: BTreeMap<String, usize> = BTreeMap::new();
    let mut alias_sets: Vec<(Vec<String>, String)> = Vec::new();
    for g in raw.group {
        let gline = lines.at(g.name.span().start);
        let name = g.name.into_inner();
        if let Some(first) = names.get(&name) {
            errors.push(err(
                gline,
                format!("group name '{name}' is used more than once (first at line {first})"),
            ));
        } else {
            names.insert(name.clone(), gline);
        }
        if g.output.is_empty() {
            errors.push(err(gline, format!("group '{name}' has no outputs")));
        }

        let mut outputs = Vec::new();
        let mut seen_ws = BTreeSet::new();
        let mut reported_ws = BTreeSet::new();
        for o in g.output {
            let mline = lines.at(o.monitor.span().start);
            let monitor = o.monitor.into_inner();
            let what = format!("group '{name}', output '{monitor}'");
            if !defined.contains(&monitor) {
                errors.push(err(
                    mline,
                    format!("group '{name}': unknown monitor alias '{monitor}'"),
                ));
            }

            let mode = match &o.mode {
                None => ModeSpec::Preferred,
                Some(m) => parse_mode(m.get_ref()).unwrap_or_else(|| {
                    errors.push(err(
                        lines.at(m.span().start),
                        format!(
                            "{what}: invalid mode '{}' (expected \"preferred\", \"WxH\" or \"WxH@Hz\")",
                            m.get_ref()
                        ),
                    ));
                    ModeSpec::Preferred
                }),
            };

            let transform = match &o.transform {
                None => Transform::Normal,
                Some(t) => {
                    let parsed = match t.get_ref() {
                        toml::Value::Integer(i) => Transform::from_config(*i),
                        toml::Value::String(s) => Transform::from_config(s.as_str()),
                        _ => None,
                    };
                    parsed.unwrap_or_else(|| {
                        errors.push(err(
                            lines.at(t.span().start),
                            format!(
                                "{what}: unknown transform {} (expected 0, 90, 180, 270, \"flipped\", \"flipped-90\", \"flipped-180\" or \"flipped-270\")",
                                t.get_ref()
                            ),
                        ));
                        Transform::Normal
                    })
                }
            };

            let (scale, sline) = match &o.scale {
                Some(s) => (*s.get_ref(), lines.at(s.span().start)),
                None => (1.0, mline),
            };
            if !scale::in_range(scale) {
                errors.push(err(
                    sline,
                    format!("{what}: scale must be above 0.1 and at most 10, got {scale}"),
                ));
            }

            let position = match &o.position {
                Some(p) => match p.get_ref().as_slice() {
                    &[x, y] => (x, y),
                    other => {
                        let n = other.len();
                        errors.push(err(
                            lines.at(p.span().start),
                            format!(
                                "{what}: position must be [x, y], got {n} element{}",
                                if n == 1 { "" } else { "s" }
                            ),
                        ));
                        (0, 0)
                    }
                },
                None if o.enabled => {
                    errors.push(err(mline, format!("{what}: position is required")));
                    (0, 0)
                }
                None => (0, 0),
            };

            let (workspaces, wline) = match o.workspaces {
                Some(w) => {
                    let line = lines.at(w.span().start);
                    (w.into_inner(), line)
                }
                None => (Vec::new(), mline),
            };
            for &ws in &workspaces {
                if ws == 0 {
                    errors.push(err(
                        wline,
                        format!("{what}: workspace 0 is not valid; workspace ids start at 1"),
                    ));
                } else if ws > i32::MAX as u32 {
                    errors.push(err(
                        wline,
                        format!("{what}: workspace {ws} is too large (at most {})", i32::MAX),
                    ));
                } else if !seen_ws.insert(ws) && reported_ws.insert(ws) {
                    errors.push(err(
                        wline,
                        format!("group '{name}': workspace {ws} is listed more than once"),
                    ));
                }
            }
            if !o.enabled && !workspaces.is_empty() {
                errors.push(err(
                    wline,
                    format!("{what}: a disabled output must not list workspaces"),
                ));
            }

            outputs.push(OutputCfg {
                monitor,
                enabled: o.enabled,
                mode,
                position,
                scale,
                transform,
                workspaces,
            });
        }

        if !outputs.is_empty() && outputs.iter().all(|o| !o.enabled) {
            errors.push(err(
                gline,
                format!("group '{name}': every output is disabled"),
            ));
        }

        // Alias multiset: a group with two outputs on one alias differs from
        // a group with one output on it.
        let mut set: Vec<String> = outputs.iter().map(|o| o.monitor.clone()).collect();
        set.sort();
        if !set.is_empty() {
            if let Some((_, other)) = alias_sets.iter().find(|(s, _)| *s == set) {
                errors.push(err(
                    gline,
                    format!(
                        "groups '{other}' and '{name}' have the same monitors ({})",
                        set.join(", ")
                    ),
                ));
            } else {
                alias_sets.push((set, name.clone()));
            }
        }

        groups.push(Group { name, outputs });
    }

    if errors.is_empty() {
        Ok(Config {
            monitors,
            groups,
            settings: raw.settings,
        })
    } else {
        errors.sort_by_key(|e| e.line.unwrap_or(usize::MAX));
        Err(errors)
    }
}

/// A `[monitors]` value: a string (exact) or a table with exactly one of
/// `desc` (exact) or `regex`, plus an optional `internal`. Errors point at
/// the offending value's line.
fn alias_from_raw(
    name: &str,
    raw: &Spanned<RawAlias>,
    lines: &Lines,
) -> Result<Alias, ConfigError> {
    let table = match raw.get_ref() {
        RawAlias::Plain(s) => {
            return Ok(Alias {
                pattern: Pattern::Exact(s.clone()),
                internal: false,
            })
        }
        RawAlias::Other(kind) => {
            return Err(err(
                lines.at(raw.span().start),
                format!(
                    "alias '{name}' must be a string or a table with desc or regex, not {kind}"
                ),
            ))
        }
        RawAlias::Table(t) => t,
    };
    let at = |v: &Spanned<toml::Value>| lines.at(v.span().start);
    if let Some((k, v)) = table
        .iter()
        .find(|(k, _)| !matches!(k.as_str(), "desc" | "regex" | "internal"))
    {
        return Err(err(
            at(v),
            format!("alias '{name}': unknown key '{k}' (expected desc, regex or internal)"),
        ));
    }
    let internal = match table.get("internal") {
        None => false,
        Some(v) => match v.get_ref() {
            toml::Value::Boolean(b) => *b,
            _ => {
                return Err(err(
                    at(v),
                    format!("alias '{name}': internal must be true or false"),
                ))
            }
        },
    };
    let pattern = match (table.get("desc"), table.get("regex")) {
        (Some(d), None) => match d.get_ref() {
            toml::Value::String(s) => Pattern::Exact(s.clone()),
            _ => return Err(err(at(d), format!("alias '{name}': desc must be a string"))),
        },
        (None, Some(r)) => match r.get_ref() {
            toml::Value::String(src) => compile_regex(src)
                .map_err(|e| err(at(r), format!("alias '{name}': invalid regex '{src}': {e}")))?,
            _ => {
                return Err(err(
                    at(r),
                    format!("alias '{name}': regex must be a string"),
                ))
            }
        },
        (Some(_), Some(r)) => {
            return Err(err(
                at(r),
                format!("alias '{name}' needs exactly one of desc or regex, not both"),
            ))
        }
        (None, None) => {
            let line = table
                .values()
                .map(at)
                .min()
                .unwrap_or_else(|| lines.at(raw.span().start));
            return Err(err(
                line,
                format!("alias '{name}' needs exactly one of desc or regex"),
            ));
        }
    };
    Ok(Alias { pattern, internal })
}

/// Validates `source` on its own first (wrapping could turn an invalid
/// source like `a)|(b` into a valid one), then compiles it anchored as
/// `^(?:source)$`. A valid source makes that wrapper fail to parse only when
/// it ends inside a `(?x)` comment, which swallows the `)$`; then a newline
/// ends the comment (in `(?x)` mode it is ignored whitespace).
fn compile_regex(source: &str) -> Result<Pattern, String> {
    let hir = regex_syntax::parse(source).map_err(|e| match &e {
        regex_syntax::Error::Parse(p) => p.kind().to_string(),
        regex_syntax::Error::Translate(t) => t.kind().to_string(),
        _ => e.to_string(),
    })?;
    let min_len = hir.properties().minimum_len().unwrap_or(0);
    let mut anchored = format!("^(?:{source})$");
    if regex_syntax::parse(&anchored).is_err() {
        anchored = format!("^(?:{source}\n)$");
    }
    let re = regex::Regex::new(&anchored).map_err(|e| e.to_string())?;
    Ok(Pattern::Regex {
        source: source.to_string(),
        re,
        min_len,
    })
}

/// `"preferred"`, `"WxH"` or `"WxH@R"` with R in Hz (decimals allowed,
/// rounded to mHz). Width, height and refresh must be positive.
fn parse_mode(s: &str) -> Option<ModeSpec> {
    if s == "preferred" {
        return Some(ModeSpec::Preferred);
    }
    let (size, rate) = match s.split_once('@') {
        Some((size, rate)) => (size, Some(rate)),
        None => (s, None),
    };
    let (w, h) = size.split_once('x')?;
    let width = positive_int(w)?;
    let height = positive_int(h)?;
    let refresh_mhz = match rate {
        None => None,
        Some(r) => {
            let digits = r.chars().all(|c| c.is_ascii_digit() || c == '.');
            if r.is_empty() || !digits {
                return None;
            }
            let hz: f64 = r.parse().ok()?;
            let mhz = (hz * 1000.0).round();
            if !(mhz >= 1.0 && mhz <= f64::from(i32::MAX)) {
                return None;
            }
            Some(mhz as i32)
        }
    };
    Some(ModeSpec::Exact {
        width,
        height,
        refresh_mhz,
    })
}

fn positive_int(s: &str) -> Option<i32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&n| n > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Transform;

    /// The spec's Config example, verbatim.
    const SPEC_EXAMPLE: &str = r#"[monitors]
# alias = "make model serial" (same string as Hyprland's desc:, no connector)
laptop      = "Lenovo Group Limited 0x40A9"
home-dell   = "Dell Inc. DELL S2722DC ABC1234"
home-lg     = "LG Electronics M2280D 0x01010101"
office-dell = { regex = 'Dell Inc\. DELL P2425HE .*' }

[[group]]
name = "home"
  [[group.output]]
  monitor    = "home-dell"
  mode       = "preferred"        # or "2560x1440@59.95"
  position   = [0, 0]
  scale      = 1.0                # optional, default 1.0
  transform  = 0                  # 0, 90, 180, 270, flipped, flipped-90, flipped-180, flipped-270; optional
  workspaces = [1, 2, 3]          # optional; first one is the monitor's default
  [[group.output]]
  monitor    = "home-lg"
  position   = [-1080, 0]
  transform  = 90
  workspaces = [4, 5]
  [[group.output]]
  monitor    = "laptop"
  position   = [320, 1440]

[[group]]
name = "hot-desk"
  [[group.output]]
  monitor    = "office-dell"
  position   = [0, 0]
  workspaces = [1, 2, 3]
  [[group.output]]
  monitor    = "laptop"
  position   = [0, 1080]
"#;

    const AB: &str = "[monitors]\na = \"A\"\nb = \"B\"\n";

    /// Parses `AB` + `rest` and returns the single error it must produce.
    fn single_error(rest: &str) -> ConfigError {
        let text = format!("{AB}{rest}");
        let errs = parse(&text).unwrap_err();
        assert_eq!(errs.len(), 1, "expected one error, got {errs:?}");
        errs.into_iter().next().unwrap()
    }

    #[test]
    fn parses_spec_example() {
        let c = parse(SPEC_EXAMPLE).unwrap();
        assert_eq!(c.groups.len(), 2);
        assert_eq!(c.groups[0].outputs[0].workspaces, vec![1, 2, 3]);
        assert_eq!(c.groups[0].outputs[1].transform, Transform::R90);
        assert!(matches!(c.groups[0].outputs[0].mode, ModeSpec::Preferred));
        assert_eq!(c.settings.debounce_ms, 1000);
    }

    #[test]
    fn spec_example_defaults() {
        let c = parse(SPEC_EXAMPLE).unwrap();
        let laptop = &c.groups[0].outputs[2];
        assert_eq!(laptop.monitor, "laptop");
        assert!(laptop.enabled);
        assert!(matches!(laptop.mode, ModeSpec::Preferred));
        assert_eq!(laptop.position, (320, 1440));
        assert_eq!(laptop.scale, 1.0);
        assert_eq!(laptop.transform, Transform::Normal);
        assert!(laptop.workspaces.is_empty());
        assert_eq!(c.groups[1].name, "hot-desk");
        assert_eq!(c.settings, Settings::default());
        assert!(matches!(
            &c.monitors["laptop"],
            Alias { pattern: Pattern::Exact(s), internal: false } if s == "Lenovo Group Limited 0x40A9"
        ));
    }

    #[test]
    fn regex_alias_is_anchored_with_min_len() {
        let c = parse(SPEC_EXAMPLE).unwrap();
        let p = &c.monitors["office-dell"].pattern;
        assert!(p.matches("Dell Inc. DELL P2425HE 6DQV004"));
        assert!(!p.matches("XDell Inc. DELL P2425HE 6DQV004"));
        assert!(matches!(p, Pattern::Regex { min_len: 23, .. }));
    }

    #[test]
    fn regex_alternation_is_anchored_as_a_whole() {
        let c = parse("[monitors]\nx = { regex = 'AA|B' }\n").unwrap();
        let p = &c.monitors["x"].pattern;
        assert!(p.matches("AA"));
        assert!(p.matches("B"));
        assert!(!p.matches("AAX"));
        assert!(!p.matches("XB"));
        assert!(matches!(p, Pattern::Regex { min_len: 1, .. }));
        // Invalid on its own even though `^(?:a)|(b)$` would compile.
        let errs = parse("[monitors]\nx = { regex = 'a)|(b' }\n").unwrap_err();
        assert!(errs[0].message.contains("invalid regex"), "{}", errs[0]);
    }

    #[test]
    fn integer_scale_is_accepted() {
        let c = parse(&format!(
            "{AB}[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nscale = 2\n"
        ))
        .unwrap();
        assert_eq!(c.groups[0].outputs[0].scale, 2.0);
    }

    #[test]
    fn alias_table_forms() {
        let c = parse(
            "[monitors]\n\
             p = { desc = \"Panel X\", internal = true }\n\
             q = { regex = 'Q .*', internal = true }\n\
             r = { desc = \"R\" }\n",
        )
        .unwrap();
        assert!(
            matches!(&c.monitors["p"], Alias { pattern: Pattern::Exact(s), internal: true } if s == "Panel X")
        );
        assert!(matches!(
            &c.monitors["q"],
            Alias {
                pattern: Pattern::Regex { .. },
                internal: true
            }
        ));
        assert!(matches!(
            &c.monitors["r"],
            Alias {
                pattern: Pattern::Exact(_),
                internal: false
            }
        ));
        assert!(c.monitors["p"].pattern.matches("Panel X"));
        assert!(!c.monitors["p"].pattern.matches("Panel X2"));
    }

    #[test]
    fn alias_table_needs_exactly_one_of_desc_or_regex() {
        let errs = parse(
            "[monitors]\nx = { desc = \"A\", regex = 'A' }\ny = { internal = true }\nz = 5\n",
        )
        .unwrap_err();
        assert_eq!(errs.len(), 3, "{errs:?}");
        assert!(errs
            .iter()
            .any(|e| e.line == Some(2) && e.message.contains("'x'")));
        assert!(errs
            .iter()
            .any(|e| e.line == Some(3) && e.message.contains("'y'")));
        assert!(errs
            .iter()
            .any(|e| e.line == Some(4) && e.message.contains("'z'")));
    }

    #[test]
    fn mode_string_parses() {
        assert_eq!(parse_mode("preferred"), Some(ModeSpec::Preferred));
        assert_eq!(
            parse_mode("2560x1440@59.95"),
            Some(ModeSpec::Exact {
                width: 2560,
                height: 1440,
                refresh_mhz: Some(59950)
            })
        );
        assert_eq!(
            parse_mode("1920x1080"),
            Some(ModeSpec::Exact {
                width: 1920,
                height: 1080,
                refresh_mhz: None
            })
        );
        assert_eq!(
            parse_mode("1920x1080@60"),
            Some(ModeSpec::Exact {
                width: 1920,
                height: 1080,
                refresh_mhz: Some(60000)
            })
        );
        for bad in [
            "",
            "1920",
            "1920x",
            "x1080",
            "0x1080",
            "1920x1080@",
            "1920x1080@0",
            "1920x1080@-60",
            "axb",
            "1920x1080@60Hz",
        ] {
            assert_eq!(parse_mode(bad), None, "{bad:?}");
        }
        let c = parse(&format!(
            "{AB}[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nmode = \"2560x1440@59.95\"\n"
        ))
        .unwrap();
        assert_eq!(
            c.groups[0].outputs[0].mode,
            ModeSpec::Exact {
                width: 2560,
                height: 1440,
                refresh_mhz: Some(59950)
            }
        );
    }

    #[test]
    fn invalid_mode_error_has_line() {
        let e = single_error("[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nmode = \"big\"\n");
        assert_eq!(e.line, Some(9));
        assert!(e.message.contains("big"), "{e}");
    }

    #[test]
    fn undefined_alias_error_has_line() {
        let errs = parse("[monitors]\na = \"A\"\n[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"nope\"\nposition = [0,0]\n").unwrap_err();
        assert!(errs
            .iter()
            .any(|e| e.line == Some(6) && e.message.contains("nope")));
    }

    #[test]
    fn syntax_error_has_line() {
        let errs = parse("[monitors]\na = \"A\"\nb = \n").unwrap_err();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].line, Some(3));
    }

    #[test]
    fn unknown_field_is_rejected_with_line() {
        let errs = parse(&format!(
            "{AB}[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nworkspace = [1]\n"
        ))
        .unwrap_err();
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].line, Some(9));
        assert!(errs[0].message.contains("workspace"), "{}", errs[0]);
    }

    #[test]
    fn missing_file_error_names_path() {
        let errs = load(Path::new("/nonexistent/workspace-rs.toml")).unwrap_err();
        assert!(errs[0]
            .to_string()
            .contains("/nonexistent/workspace-rs.toml"));
    }

    #[test]
    fn load_reads_file_and_tags_errors_with_path() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.toml");
        std::fs::write(&good, SPEC_EXAMPLE).unwrap();
        assert_eq!(load(&good).unwrap().groups.len(), 2);

        let bad = dir.path().join("bad.toml");
        std::fs::write(&bad, "[monitors]\na = \"A\"\n[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"nope\"\nposition = [0,0]\n").unwrap();
        let errs = load(&bad).unwrap_err();
        assert_eq!(errs[0].path.as_deref(), Some(bad.as_path()));
        assert!(
            errs[0]
                .to_string()
                .starts_with(&format!("{}:6: ", bad.display())),
            "{}",
            errs[0]
        );
    }

    #[test]
    fn config_error_display_omits_missing_parts() {
        let e = |path: Option<&str>, line| ConfigError {
            path: path.map(PathBuf::from),
            line,
            message: "boom".into(),
        };
        assert_eq!(e(Some("/c.toml"), Some(4)).to_string(), "/c.toml:4: boom");
        assert_eq!(e(Some("/c.toml"), None).to_string(), "/c.toml: boom");
        assert_eq!(e(None, Some(4)).to_string(), "line 4: boom");
        assert_eq!(e(None, None).to_string(), "boom");
    }

    #[test]
    fn settings_table_overrides_defaults() {
        let c = parse("[settings]\ndebounce_ms = 250\nready_timeout_ms = 5000\n").unwrap();
        assert_eq!(
            c.settings,
            Settings {
                debounce_ms: 250,
                verify_timeout_ms: 2000,
                ready_timeout_ms: 5000
            }
        );
        assert_eq!(
            Settings::default(),
            Settings {
                debounce_ms: 1000,
                verify_timeout_ms: 2000,
                ready_timeout_ms: 2000
            }
        );
    }

    #[test]
    fn same_alias_twice_in_one_group_is_valid_and_distinct_from_single() {
        // Task 4's twin group: two outputs on one regex alias.
        let c = parse(
            "[monitors]\nod = { regex = 'Dell Inc\\. DELL P2425HE .*' }\n\
             [[group]]\nname = \"twin\"\n\
             [[group.output]]\nmonitor = \"od\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"od\"\nposition = [1920, 0]\n\
             [[group]]\nname = \"single\"\n\
             [[group.output]]\nmonitor = \"od\"\nposition = [0, 0]\n",
        )
        .unwrap();
        assert_eq!(c.groups.len(), 2);
    }

    #[test]
    fn validation_rejects_each_spec_case() {
        // Duplicate workspace in a group (across outputs).
        let e = single_error(
            "[[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nworkspaces = [1, 2]\n\
             [[group.output]]\nmonitor = \"b\"\nposition = [1920, 0]\nworkspaces = [2]\n",
        );
        assert!(
            e.message.contains("workspace 2") && e.message.contains("more than once"),
            "{e}"
        );
        assert_eq!(e.line, Some(13));

        // Unknown transform.
        let e = single_error(
            "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\ntransform = 45\n",
        );
        assert!(
            e.message.contains("unknown transform") && e.message.contains("45"),
            "{e}"
        );
        assert_eq!(e.line, Some(9));

        // Group with zero outputs.
        let e = single_error("[[group]]\nname = \"empty\"\n");
        assert!(
            e.message.contains("'empty'") && e.message.contains("no outputs"),
            "{e}"
        );
        assert_eq!(e.line, Some(5));

        // Two groups with the same alias set (order does not matter).
        let e = single_error(
            "[[group]]\nname = \"g1\"\n\
             [[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"b\"\nposition = [1920, 0]\n\
             [[group]]\nname = \"g2\"\n\
             [[group.output]]\nmonitor = \"b\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"a\"\nposition = [1920, 0]\n",
        );
        assert!(
            e.message.contains("'g1'")
                && e.message.contains("'g2'")
                && e.message.contains("same monitors"),
            "{e}"
        );
        assert_eq!(e.line, Some(13));

        // Invalid regex (the output that uses it must not add an unknown-alias error).
        let errs = parse(
            "[monitors]\nr = { regex = '(' }\n\
             [[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"r\"\nposition = [0, 0]\n",
        )
        .unwrap_err();
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].message.contains("invalid regex"), "{}", errs[0]);
        assert_eq!(errs[0].line, Some(2));

        // Workspaces on a disabled output.
        let e = single_error(
            "[[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nworkspaces = [1]\n\
             [[group.output]]\nmonitor = \"b\"\nenabled = false\nposition = [1920, 0]\nworkspaces = [2]\n",
        );
        assert!(
            e.message.contains("disabled") && e.message.contains("workspaces"),
            "{e}"
        );
        assert_eq!(e.line, Some(14));

        // Every output disabled.
        let e = single_error(
            "[[group]]\nname = \"off\"\n\
             [[group.output]]\nmonitor = \"a\"\nenabled = false\n\
             [[group.output]]\nmonitor = \"b\"\nenabled = false\n",
        );
        assert!(
            e.message.contains("'off'") && e.message.contains("every output"),
            "{e}"
        );
        assert_eq!(e.line, Some(5));
    }

    #[test]
    fn validation_collects_all_errors() {
        let errs = parse(
            "[monitors]\nz = { regex = '[' }\na = { regex = '(' }\n\
             [[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"nope\"\nposition = [0, 0]\ntransform = \"sideways\"\n\
             [[group]]\nname = \"empty\"\n",
        )
        .unwrap_err();
        // Alias errors come out of a BTreeMap in name order (a, z); the
        // result must be in line order.
        let lines: Vec<Option<usize>> = errs.iter().map(|e| e.line).collect();
        assert_eq!(
            lines,
            [Some(2), Some(3), Some(7), Some(9), Some(11)],
            "{errs:?}"
        );
    }

    #[test]
    fn extra_checks_reject_nonsense_values() {
        // Duplicate group name.
        let e = single_error(
            "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\n\
             [[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"b\"\nposition = [0, 0]\n",
        );
        assert!(
            e.message.contains("'g'") && e.message.contains("name"),
            "{e}"
        );
        assert_eq!(e.line, Some(10));

        // Workspace 0.
        let e = single_error(
            "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nworkspaces = [0]\n",
        );
        assert!(e.message.contains("workspace 0"), "{e}");

        // Non-positive scale.
        let e = single_error(
            "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nscale = 0.0\n",
        );
        assert!(e.message.contains("scale"), "{e}");
        for bad in ["nan", "inf", "-inf", "-1.0"] {
            let e = single_error(&format!(
                "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nscale = {bad}\n"
            ));
            assert!(e.message.contains("scale"), "{bad}: {e}");
            assert_eq!(e.line, Some(9), "{bad}: {e}");
        }

        // Workspace ids above i32::MAX (controller ruling); i32::MAX itself is fine.
        let e = single_error(
            "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nworkspaces = [2147483648]\n",
        );
        assert!(e.message.contains("2147483648"), "{e}");
        assert_eq!(e.line, Some(9));
        let c = parse(&format!(
            "{AB}[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\nworkspaces = [2147483647]\n"
        ))
        .unwrap();
        assert_eq!(c.groups[0].outputs[0].workspaces, vec![2147483647]);

        // Enabled output without a position; a disabled one may omit it.
        let e = single_error("[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\n");
        assert!(e.message.contains("position"), "{e}");
        assert_eq!(e.line, Some(7));
        let c = parse(&format!(
            "{AB}[[group]]\nname = \"g\"\n\
             [[group.output]]\nmonitor = \"a\"\nposition = [0, 0]\n\
             [[group.output]]\nmonitor = \"b\"\nenabled = false\n"
        ))
        .unwrap();
        assert_eq!(c.groups[0].outputs[1].position, (0, 0));
        assert!(!c.groups[0].outputs[1].enabled);
    }

    /// Serializes tests that touch the process environment and restores
    /// `XDG_CONFIG_HOME` and `HOME` on drop.
    struct EnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl EnvGuard {
        fn new() -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            let saved = ["XDG_CONFIG_HOME", "HOME"]
                .into_iter()
                .map(|k| (k, std::env::var_os(k)))
                .collect();
            EnvGuard { _lock: lock, saved }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn default_path_follows_xdg_config_home() {
        let _env = EnvGuard::new();
        std::env::set_var("HOME", "/home/tester");

        std::env::set_var("XDG_CONFIG_HOME", "/xdg/conf");
        assert_eq!(
            default_path(),
            PathBuf::from("/xdg/conf/workspace-rs/config.toml")
        );

        for ignored in ["", "relative/conf"] {
            std::env::set_var("XDG_CONFIG_HOME", ignored);
            assert_eq!(
                default_path(),
                PathBuf::from("/home/tester/.config/workspace-rs/config.toml"),
                "XDG_CONFIG_HOME={ignored:?}"
            );
        }

        std::env::remove_var("XDG_CONFIG_HOME");
        assert_eq!(
            default_path(),
            PathBuf::from("/home/tester/.config/workspace-rs/config.toml")
        );
    }

    #[test]
    fn position_must_have_two_elements() {
        for (bad, len) in [("[1,920, 0]", 3), ("[5]", 1), ("[]", 0)] {
            let e = single_error(&format!(
                "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\nposition = {bad}\n"
            ));
            assert!(
                e.message.contains("position") && e.message.contains(&format!("{len} element")),
                "{bad}: {e}"
            );
            assert_eq!(e.line, Some(8), "{bad}: {e}");
        }
    }

    #[test]
    fn alias_errors_point_at_the_offending_value() {
        // Header table: the regex line, not the table header or line 1.
        let errs = parse("[monitors]\na = \"A\"\n[monitors.x]\nregex = '('\n").unwrap_err();
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].message.contains("invalid regex"), "{}", errs[0]);
        assert_eq!(errs[0].line, Some(4));

        // Multi-line inline table (TOML 1.1): the regex line, not the opening brace.
        let errs = parse("[monitors]\nx = {\n  internal = true,\n  regex = '('\n}\n").unwrap_err();
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].message.contains("invalid regex"), "{}", errs[0]);
        assert_eq!(errs[0].line, Some(4));

        // Wrong-typed keys in a header table: each at its own line.
        let errs = parse("[monitors.y]\ndesc = 5\n[monitors.z]\nregex = 'Z'\ninternal = \"yes\"\n")
            .unwrap_err();
        let got: Vec<(Option<usize>, bool)> = errs
            .iter()
            .map(|e| {
                (
                    e.line,
                    e.message.contains("desc") || e.message.contains("internal"),
                )
            })
            .collect();
        assert_eq!(got, [(Some(2), true), (Some(5), true)], "{errs:?}");
    }

    #[test]
    fn a_scale_outside_the_range_is_refused_with_its_line_and_the_range() {
        let with = |scale: &str| {
            format!(
                "{AB}[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\n\
                 position = [0, 0]\nscale = {scale}\n"
            )
        };
        for bad in ["0.1", "0.05", "10.001", "11", "1e300"] {
            let errors = parse(&with(bad)).unwrap_err();
            assert_eq!(errors.len(), 1, "{bad}: {errors:?}");
            assert_eq!(errors[0].line, Some(9), "{bad}");
            let message = &errors[0].message;
            assert!(
                message.contains("above 0.1 and at most 10"),
                "{bad}: {message}"
            );
        }
        for good in ["0.11", "10", "10.0"] {
            assert!(parse(&with(good)).is_ok(), "{good}");
        }
    }

    #[test]
    fn scale_error_points_at_scale_line() {
        let e = single_error(
            "[[group]]\nname = \"g\"\n[[group.output]]\nmonitor = \"a\"\n\
             position = [0, 0]\nmode = \"preferred\"\nscale = 0.0\n",
        );
        assert!(e.message.contains("scale"), "{e}");
        assert_eq!(e.line, Some(10));
    }

    #[test]
    fn extended_mode_comment_does_not_swallow_anchors() {
        let c = parse("[monitors]\nx = { regex = '(?x)abc # tail' }\n").unwrap();
        let p = &c.monitors["x"].pattern;
        assert!(p.matches("abc"));
        assert!(!p.matches("abcX"));
        assert!(!p.matches("Xabc"));
        assert!(matches!(p, Pattern::Regex { min_len: 3, .. }));
        // A plain regex still needs no trailing newline in the key.
        let c = parse("[monitors]\nx = { regex = 'abc' }\n").unwrap();
        assert!(c.monitors["x"].pattern.matches("abc"));
        assert!(!c.monitors["x"].pattern.matches("abc\n"));
    }

    #[test]
    fn nested_repetitions_keep_their_meaning() {
        let pat = |src: &str| {
            let c = parse(&format!("[monitors]\nx = {{ regex = '{src}' }}\n")).unwrap();
            c.monitors["x"].pattern.clone()
        };
        let p = pat(r"DELL(?:\w+)?");
        assert!(p.matches("DELL"));
        assert!(p.matches("DELLX"));
        let p = pat("(?:[0-9]{4})?");
        assert!(p.matches(""));
        assert!(p.matches("1234"));
        assert!(!p.matches("12"));
        let p = pat("(?:a+)?");
        assert!(p.matches(""));
        assert!(p.matches("aaa"));
        let p = pat("Dell P2425HE ?(?:[0-9]{4})?");
        assert!(p.matches("Dell P2425HE"));
        assert!(p.matches("Dell P2425HE 1234"));
        assert!(!p.matches("Dell P2425HE 12"));
    }

    #[test]
    fn regex_error_messages_are_one_line() {
        for src in ["(", "[", "a)|(b", "x{2,1}", "(?:\\w{100}){1000}"] {
            let errs = parse(&format!("[monitors]\nx = {{ regex = '{src}' }}\n")).unwrap_err();
            assert_eq!(errs.len(), 1, "{src}: {errs:?}");
            assert!(
                errs[0].message.contains("invalid regex"),
                "{src}: {}",
                errs[0]
            );
            assert!(
                !errs[0].message.contains('\n'),
                "{src}: {:?}",
                errs[0].message
            );
        }
        // A regex source with an embedded newline (TOML basic string) is
        // quoted in the message; the message must still be one line.
        let errs = parse("[monitors]\nx = { regex = \"a\\n(\" }\n").unwrap_err();
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].message.contains("invalid regex"), "{}", errs[0]);
        assert!(!errs[0].message.contains('\n'), "{:?}", errs[0].message);
        // Same for a group name with an embedded newline.
        let e = single_error("[[group]]\nname = \"two\\nlines\"\n");
        assert!(e.message.contains("no outputs"), "{e}");
        assert!(!e.message.contains('\n'), "{:?}", e.message);
    }
}
