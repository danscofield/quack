//! Minimal `--name value` option parsing and process helpers shared by the commands.
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// Parsed `--name value` options.
#[derive(Debug, Default)]
pub struct Opts(BTreeMap<String, String>);

impl Opts {
    /// Parses `args` as `--name value` pairs. `allowed` lists the accepted names.
    ///
    /// # Errors
    /// Returns a message naming the offending argument.
    pub fn parse<I: IntoIterator<Item = String>>(args: I, allowed: &[&str]) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            let Some(name) = a.strip_prefix("--") else {
                return Err(format!("unexpected argument `{a}`"));
            };
            if !allowed.contains(&name) {
                return Err(format!("unknown option `{a}` (expected one of: {})", allowed.join(", ")));
            }
            let v = it.next().ok_or_else(|| format!("option `{a}` needs a value"))?;
            map.insert(name.to_owned(), v);
        }
        Ok(Self(map))
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// The value of a required option.
    ///
    /// # Errors
    /// Returns a message naming the missing option.
    pub fn require(&self, name: &str) -> Result<&str, String> {
        self.get(name).ok_or_else(|| format!("missing required option `--{name}`"))
    }
}

/// Runs `cmd` to completion with inherited output.
///
/// # Errors
/// Returns a message if the program cannot start or exits unsuccessfully.
pub fn run(cmd: &mut Command) -> Result<(), String> {
    let desc = format!("{cmd:?}");
    let status = cmd.status().map_err(|e| format!("cannot run {desc}: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{desc} failed with {status}")) }
}

/// Runs `cmd` and returns trimmed stdout.
///
/// # Errors
/// Returns a message if the program cannot start or exits unsuccessfully.
pub fn capture(cmd: &mut Command) -> Result<String, String> {
    let desc = format!("{cmd:?}");
    let out = cmd.output().map_err(|e| format!("cannot run {desc}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!("{desc} failed with {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// The workspace root (the parent of the `xtask` crate).
#[must_use]
pub fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap_or_else(|| Path::new("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_pairs_and_rejects_bad_input() {
        let o = Opts::parse(v(&["--config", "a.toml"]), &["config"]).unwrap();
        assert_eq!(o.get("config"), Some("a.toml"));
        assert!(o.require("other").unwrap_err().contains("--other"));
        assert!(Opts::parse(v(&["--nope", "x"]), &["config"]).unwrap_err().contains("--nope"));
        assert!(Opts::parse(v(&["--config"]), &["config"]).unwrap_err().contains("--config"));
        assert!(Opts::parse(v(&["stray"]), &["config"]).unwrap_err().contains("stray"));
    }
}
