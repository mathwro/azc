use std::{error::Error, ffi::OsString, fmt};

#[derive(Debug, Eq, PartialEq)]
pub enum Command {
    Interactive {
        refresh: bool,
    },
    Switch {
        query: String,
        refresh: bool,
    },
    Previous {
        refresh: bool,
    },
    Current {
        refresh: bool,
    },
    Tenant {
        query: Option<String>,
        refresh: bool,
    },
    Help,
    Version,
}

pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, CliError> {
    let arguments = arguments
        .into_iter()
        .map(|argument| {
            argument
                .into_string()
                .map_err(|_| CliError("arguments must be valid Unicode".to_owned()))
        })
        .collect::<Result<Vec<_>, _>>()?;

    match arguments.as_slice() {
        [command, rest @ ..] if command == "version" => {
            if rest.is_empty() {
                return Ok(Command::Version);
            }
            if rest
                .iter()
                .all(|arg| matches!(arg.as_str(), "-h" | "--help"))
            {
                return Ok(Command::Help);
            }
            return Err(CliError(
                "'azc version' takes no arguments; use 'azc -- version ...' to search subscriptions"
                    .to_owned(),
            ));
        }
        [command, ..] if command == "tenant" => {
            return parse_query(arguments.into_iter().skip(1), false, |parsed, refresh| {
                let query = match parsed {
                    ParsedQuery::Interactive => None,
                    ParsedQuery::Switch(query) => Some(query),
                    ParsedQuery::Previous | ParsedQuery::Current(_) => {
                        unreachable!("top-level shortcuts are disabled in tenant mode")
                    }
                };
                Ok(Command::Tenant { query, refresh })
            });
        }
        _ => {}
    }

    parse_query(arguments, true, |parsed, refresh| match parsed {
        ParsedQuery::Current(Some(_)) => Err(CliError(
            "'--current' cannot be combined with a query; run 'azc --help' for usage".to_owned(),
        )),
        ParsedQuery::Current(None) => Ok(Command::Current { refresh }),
        ParsedQuery::Previous => Ok(Command::Previous { refresh }),
        ParsedQuery::Switch(query) => Ok(Command::Switch { query, refresh }),
        ParsedQuery::Interactive => Ok(Command::Interactive { refresh }),
    })
}

#[derive(Debug, Eq, PartialEq)]
enum ParsedQuery {
    Interactive,
    Switch(String),
    Previous,
    Current(Option<String>),
}

/// Parses the options and query words shared by the top-level command and `tenant`.
fn parse_query(
    arguments: impl IntoIterator<Item = String>,
    top_level: bool,
    command: impl FnOnce(ParsedQuery, bool) -> Result<Command, CliError>,
) -> Result<Command, CliError> {
    let mut refresh = false;
    let mut current = false;
    let mut dash_tokens = 0usize;
    let mut positional_only = false;
    let mut query_parts = Vec::new();

    for argument in arguments {
        if positional_only {
            query_parts.push(argument);
            continue;
        }

        match argument.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "-r" | "--refresh" => refresh = true,
            "-c" | "--current" if top_level => current = true,
            "-" if top_level => {
                dash_tokens += 1;
                query_parts.push(argument);
            }
            value if value.starts_with('-') => {
                return Err(CliError(format!(
                    "unknown option '{value}'; run 'azc --help' for usage"
                )));
            }
            _ => query_parts.push(argument),
        }
    }

    if current {
        let query = (!query_parts.is_empty()).then(|| query_parts.join(" "));
        return command(ParsedQuery::Current(query), refresh);
    }
    if dash_tokens == 1 && query_parts.len() == 1 {
        return command(ParsedQuery::Previous, refresh);
    }
    let parsed = if query_parts.is_empty() {
        ParsedQuery::Interactive
    } else {
        ParsedQuery::Switch(query_parts.join(" "))
    };
    command(parsed, refresh)
}

pub fn help() -> &'static str {
    "azc — fast Azure CLI subscription and tenant switching

USAGE:
    azc [OPTIONS] [QUERY...]
    azc - [--refresh]
    azc tenant [OPTIONS] [QUERY...]

COMMANDS:
    azc                 Open the searchable subscription list
    azc <query>         Switch to the unique best subscription match
    azc -               Switch back to the previous subscription
    azc -c, --current   Print the active subscription and tenant
    azc tenant          Open the tenant picker
    azc tenant <query>  Switch to the unique best tenant match
    azc version         Print the installed version

OPTIONS:
    -c, --current       Print the active subscription and tenant
    -r, --refresh       Refresh from Azure; bypass cached picker results
    -h, --help          Print help
    -V, --version       Print version
    --                  Treat remaining arguments as a query, including command names

INTERACTIVE KEYS:
    Type                Filter immediately
    Up/Down             Move selection
    Alt+j/k             Move selection (Vim)
    Ctrl+P/N            Move selection (Emacs)
    PageUp/PageDown     Move selection by one visible page
    Home/End            Jump to first/last match
    Ctrl+T              Switch between subscriptions and tenants (full picker)
    Ctrl+A              Toggle current/drilled-down tenant vs. all tenants
                        (subscription full picker)
    Ctrl+R              Refresh from Azure in the background (full picker);
                        Enter waits for the refreshed list, then switches
    Ctrl+B              Leave a shortlist for the full picker; clear search
    Enter               Open tenant's subscriptions / switch to subscription
    Esc, Ctrl+C         Cancel
    Backspace           Delete previous character
    Ctrl+W, Alt+Bksp    Delete previous word
    Ctrl+U              Clear search

MATCHING AND RECOVERY:
    Match names and IDs case-insensitively. Separated name fragments match in
    any order when every fragment occurs; contiguous matches rank higher.
    With terminal stdin and stdout, tied best matches open a shortlist;
    no match opens the full picker with the query ready to edit. Otherwise,
    return an error without prompting. Handoffs reuse loaded account data.
    Shortlists support search, navigation, Enter, cancellation, and Ctrl+B;
    Ctrl+T/A/R are disabled until Ctrl+B opens the full list. Ctrl+B clears
    the query and retains the highlighted context. Esc / Ctrl+C always cancel.
    A tenant shortlist switches via its current/first subscription on Enter.

TENANT PICKER:
    Without a query, subscriptions default to the active Azure CLI tenant.
    Press Ctrl+A in the subscription picker to search across all tenants at
    once, or press it again to return to the scoped/current tenant.
    Show display name (domain), or domain when the name is missing or a GUID.
    Tenant IDs appear on a second line. In the full picker, Enter opens that
    tenant's subscriptions; only subscription Enter changes context.
    Ctrl+T returns to tenants, then back to the scoped subscriptions.
    Esc / Ctrl+C cancel without switching.
    Direct-query recovery keeps cross-tenant choices until a tenant is opened.

INTERACTIVE LOADING:
    Show the last picker snapshot (up to seven days old), then update in
    the background. Subscriptions appear before tenant names finish loading.
    Direct queries never use the picker cache.

AUTHENTICATION RECOVERY:
    If a selected context is missing or needs authentication, offer az login
    for its tenant, then retry the same subscription ID once. Sign-in requires
    y/yes confirmation; the default is to cancel. Without terminal input and
    error output, print sign-in instructions instead of prompting.

AZURE OUTPUT:
    Request UTF-8 from Azure CLI. Support Windows system ANSI output both
    natively and through WSL interop, without replacing Unicode characters.
    WSL encoding detection uses powershell.exe on PATH only when needed.

ENVIRONMENT:
    AZC_AZ_BIN           Azure CLI executable override (default: az)
    AZURE_CONFIG_DIR     Azure configuration and picker cache directory
                         (default: ~/.azure)
"
}

#[derive(Debug, Eq, PartialEq)]
pub struct CliError(String);

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for CliError {}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::{Command, parse};

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn no_query_opens_interactive_mode() {
        assert_eq!(
            parse(args(&[])).unwrap(),
            Command::Interactive { refresh: false }
        );
    }

    #[test]
    fn joins_query_words_and_accepts_refresh_anywhere() {
        assert_eq!(
            parse(args(&["human", "--refresh", "resources"])).unwrap(),
            Command::Switch {
                query: "human resources".to_owned(),
                refresh: true,
            }
        );
    }

    #[test]
    fn separator_allows_a_query_starting_with_a_dash() {
        assert_eq!(
            parse(args(&["--", "-sandbox"])).unwrap(),
            Command::Switch {
                query: "-sandbox".to_owned(),
                refresh: false,
            }
        );
    }

    #[test]
    fn treats_update_as_ordinary_subscription_query() {
        assert_eq!(
            parse(args(&["update"])).unwrap(),
            Command::Switch {
                query: "update".to_owned(),
                refresh: false,
            }
        );
        assert_eq!(
            parse(args(&["update", "prod"])).unwrap(),
            Command::Switch {
                query: "update prod".to_owned(),
                refresh: false,
            }
        );
    }

    #[test]
    fn recognizes_version_and_tenant_commands_and_rejects_extra_version_args() {
        assert_eq!(parse(args(&["version"])).unwrap(), Command::Version);
        assert_eq!(parse(args(&["version", "--help"])).unwrap(), Command::Help);
        assert_eq!(parse(args(&["version", "-h"])).unwrap(), Command::Help);
        assert!(parse(args(&["version", "extra"])).is_err());
        assert!(parse(args(&["version", "--wat"])).is_err());
        assert_eq!(
            parse(args(&["tenant"])).unwrap(),
            Command::Tenant {
                query: None,
                refresh: false,
            }
        );
        assert_eq!(
            parse(args(&["tenant", "1000", "--refresh"])).unwrap(),
            Command::Tenant {
                query: Some("1000".to_owned()),
                refresh: true,
            }
        );
    }

    #[test]
    fn recognizes_previous_subscription_shortcut_unless_escaped() {
        assert_eq!(
            parse(args(&["-"])).unwrap(),
            Command::Previous { refresh: false }
        );
        assert_eq!(
            parse(args(&["--refresh", "-"])).unwrap(),
            Command::Previous { refresh: true }
        );
        assert_eq!(
            parse(args(&["-", "-r"])).unwrap(),
            Command::Previous { refresh: true }
        );
        assert_eq!(
            parse(args(&["--", "-"])).unwrap(),
            Command::Switch {
                query: "-".to_owned(),
                refresh: false,
            }
        );
        assert_eq!(
            parse(args(&["-", "prod"])).unwrap(),
            Command::Switch {
                query: "- prod".to_owned(),
                refresh: false,
            }
        );
        assert!(parse(args(&["tenant", "-"])).is_err());
    }

    #[test]
    fn recognizes_current_flag_and_rejects_conflicting_queries() {
        assert_eq!(
            parse(args(&["-c"])).unwrap(),
            Command::Current { refresh: false }
        );
        assert_eq!(
            parse(args(&["--current", "--refresh"])).unwrap(),
            Command::Current { refresh: true }
        );
        assert!(parse(args(&["--current", "hr"])).is_err());
        assert!(parse(args(&["--current", "-"])).is_err());
        assert!(parse(args(&["tenant", "--current"])).is_err());
    }

    #[test]
    fn separator_allows_reserved_words_as_queries() {
        assert_eq!(
            parse(args(&["--", "version"])).unwrap(),
            Command::Switch {
                query: "version".to_owned(),
                refresh: false,
            }
        );
        assert_eq!(
            parse(args(&["--", "tenant"])).unwrap(),
            Command::Switch {
                query: "tenant".to_owned(),
                refresh: false,
            }
        );
    }

    #[test]
    fn rejects_unknown_options() {
        assert!(parse(args(&["--wat"])).is_err());
    }
}
