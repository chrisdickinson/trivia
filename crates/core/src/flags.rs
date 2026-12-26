use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use anyhow::{Context, Result, bail};

/// Every feature flag trivia knows. To add one, declare a `pub const` and list
/// it here, then gate on `config.flags.enabled(&flags::NAME)`.
pub const FLAGS: &[Flag] = &[];

pub const ENV_PREFIX: &str = "TRIVIA_FLAG_";

/// A boolean feature flag. `name` is kebab-case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flag {
    pub name: &'static str,
    pub description: &'static str,
    pub default: bool,
}

impl Flag {
    /// Returns the variable that sets this flag: `new-ranker` is read from
    /// `TRIVIA_FLAG_NEW_RANKER`.
    pub fn env_var(&self) -> String {
        format!("{ENV_PREFIX}{}", self.name.to_uppercase().replace('-', "_"))
    }
}

/// A flag set on the command line: `name`, `name=true` or `name=false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlagArg {
    pub name: String,
    pub enabled: bool,
}

impl FromStr for FlagArg {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        let (name, enabled) = match s.split_once('=') {
            Some((name, value)) => (name, parse_bool(value)?),
            None => (s, true),
        };
        Ok(Self { name: name.to_owned(), enabled })
    }
}

/// The layer a flag's value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Cli,
    Env,
    Config,
    Default,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Cli => "cli",
            Self::Env => "env",
            Self::Config => "config",
            Self::Default => "default",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFlag {
    pub flag: Flag,
    pub enabled: bool,
    pub source: Source,
}

/// Resolved flag values. The `Default` value has every flag at its default.
#[derive(Debug, Default, Clone)]
pub struct Flags {
    pub resolved: Vec<ResolvedFlag>,
    /// Environment variables and config keys that match no known flag.
    pub unknown: Vec<String>,
}

impl Flags {
    /// Resolves each `known` flag from the first layer that sets it: `cli`,
    /// `env`, `config`, then the flag's default. The last of repeated `cli`
    /// entries wins, and an empty variable counts as unset.
    ///
    /// An unknown name is an error in `cli`. In `env` and `config`, which
    /// outlive any one version of trivia, it is reported in `unknown`.
    pub fn resolve(
        known: &[Flag],
        cli: &[FlagArg],
        env: impl IntoIterator<Item = (String, String)>,
        config: &BTreeMap<String, bool>,
    ) -> Result<Self> {
        if let Some(arg) = cli.iter().find(|a| known.iter().all(|f| f.name != a.name)) {
            bail!("unknown flag `{}`; `trivia flags` lists known flags", arg.name);
        }
        let env: BTreeMap<String, String> = env
            .into_iter()
            .filter(|(k, v)| k.starts_with(ENV_PREFIX) && !v.is_empty())
            .collect();

        let mut resolved = Vec::with_capacity(known.len());
        for flag in known {
            let var = flag.env_var();
            let (enabled, source) = if let Some(arg) = cli.iter().rfind(|a| a.name == flag.name) {
                (arg.enabled, Source::Cli)
            } else if let Some(value) = env.get(&var) {
                (parse_bool(value).with_context(|| var)?, Source::Env)
            } else if let Some(&enabled) = config.get(flag.name) {
                (enabled, Source::Config)
            } else {
                (flag.default, Source::Default)
            };
            resolved.push(ResolvedFlag { flag: *flag, enabled, source });
        }

        let unknown_env = env.keys().filter(|k| known.iter().all(|f| f.env_var() != **k));
        let unknown_config = config.keys().filter(|k| known.iter().all(|f| f.name != **k));
        let unknown = unknown_env.chain(unknown_config).cloned().collect();
        Ok(Self { resolved, unknown })
    }

    /// Returns whether `flag` is on.
    pub fn enabled(&self, flag: &Flag) -> bool {
        self.resolved
            .iter()
            .find(|r| r.flag.name == flag.name)
            .map_or(flag.default, |r| r.enabled)
    }
}

fn parse_bool(value: &str) -> Result<bool> {
    match value {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => bail!("expected true, false, 1 or 0, got `{value}`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALPHA: Flag = Flag { name: "alpha-one", description: "", default: false };
    const BETA: Flag = Flag { name: "beta", description: "", default: true };

    #[test]
    fn test_registry_names_are_unique_kebab_case() {
        for (i, flag) in FLAGS.iter().enumerate() {
            assert!(
                flag.name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{}",
                flag.name
            );
            assert!(FLAGS[..i].iter().all(|f| f.name != flag.name), "{}", flag.name);
        }
    }

    #[test]
    fn test_each_layer_overrides_the_ones_below() -> Result<()> {
        let cli = ["alpha-one=true".parse()?];
        let env = [("TRIVIA_FLAG_ALPHA_ONE".to_owned(), "false".to_owned())];
        let config = BTreeMap::from([("alpha-one".to_owned(), true)]);
        let none = BTreeMap::new();

        for (flags, enabled, source) in [
            (Flags::resolve(&[ALPHA], &cli, env.clone(), &config)?, true, Source::Cli),
            (Flags::resolve(&[ALPHA], &[], env, &config)?, false, Source::Env),
            (Flags::resolve(&[ALPHA], &[], [], &config)?, true, Source::Config),
            (Flags::resolve(&[ALPHA], &[], [], &none)?, false, Source::Default),
        ] {
            assert_eq!(flags.resolved, [ResolvedFlag { flag: ALPHA, enabled, source }]);
            assert_eq!(flags.enabled(&ALPHA), enabled);
        }
        Ok(())
    }

    #[test]
    fn test_layers_resolve_per_flag() -> Result<()> {
        let env = [("TRIVIA_FLAG_BETA".to_owned(), "0".to_owned())];
        let flags = Flags::resolve(&[ALPHA, BETA], &["alpha-one".parse()?], env, &BTreeMap::new())?;
        assert!(flags.enabled(&ALPHA));
        assert!(!flags.enabled(&BETA));
        Ok(())
    }

    #[test]
    fn test_last_cli_value_wins() -> Result<()> {
        let cli = ["beta".parse()?, "beta=false".parse()?];
        assert!(!Flags::resolve(&[BETA], &cli, [], &BTreeMap::new())?.enabled(&BETA));
        Ok(())
    }

    #[test]
    fn test_empty_env_var_is_unset() -> Result<()> {
        let env = [("TRIVIA_FLAG_BETA".to_owned(), String::new())];
        let flags = Flags::resolve(&[BETA], &[], env, &BTreeMap::new())?;
        assert_eq!(flags.resolved[0].source, Source::Default);
        Ok(())
    }

    #[test]
    fn test_invalid_values_are_errors() {
        assert!("beta=yes".parse::<FlagArg>().is_err());
        let env = [("TRIVIA_FLAG_BETA".to_owned(), "yes".to_owned())];
        let err = Flags::resolve(&[BETA], &[], env, &BTreeMap::new()).unwrap_err();
        assert!(format!("{err:#}").contains("TRIVIA_FLAG_BETA"));
    }

    #[test]
    fn test_unknown_names_fail_on_cli_and_are_reported_elsewhere() -> Result<()> {
        let config = BTreeMap::from([("gone".to_owned(), true)]);
        assert!(Flags::resolve(&[BETA], &["gone".parse()?], [], &config).is_err());

        let env = [
            ("TRIVIA_FLAG_OLD".to_owned(), "true".to_owned()),
            ("TRIVIA_DB".to_owned(), "x.db".to_owned()),
        ];
        let flags = Flags::resolve(&[BETA], &[], env, &config)?;
        assert_eq!(flags.unknown, ["TRIVIA_FLAG_OLD", "gone"]);
        Ok(())
    }

    #[test]
    fn test_unresolved_flags_use_their_default() {
        assert!(Flags::default().enabled(&BETA));
        assert!(!Flags::default().enabled(&ALPHA));
    }
}
