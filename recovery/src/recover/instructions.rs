//! Human restore instructions for a prepared bundle.
//!
//! Commands are argument arrays. Their displayed shell form quotes every
//! literal, and operator choices stay visibly unresolved as `${NAME:?...}`,
//! which makes the shell stop instead of guessing when they are not set.
//! Nothing from object names or reports is executed or written unquoted.

use std::fmt::Write;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Arg {
    Literal(String),
    /// An environment variable the operator must set, with a hint.
    Placeholder(&'static str, &'static str),
}

pub fn literal(text: impl Into<String>) -> Arg {
    Arg::Literal(text.into())
}

/// Quote one word for POSIX shells: safe characters stay bare.
pub fn quote(word: &str) -> String {
    let safe = !word.is_empty()
        && word.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'.' | b'/' | b'=' | b':' | b',' | b'+' | b'-' | b'@')
        });
    if safe { word.into() } else { format!("'{}'", word.replace('\'', "'\\''")) }
}

/// Text from the writer or the archive, made safe to show inside a code span:
/// a conservative character set, no backticks or line breaks, bounded length.
pub fn inline(text: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || " ._-+:/(),=".contains(c);
    text.chars().take(120).map(|c| if safe(c) { c } else { '?' }).collect()
}

pub fn render(args: &[Arg]) -> String {
    args.iter()
        .map(|arg| match arg {
            Arg::Literal(text) => quote(text),
            Arg::Placeholder(name, hint) => format!("\"${{{name}:?{hint}}}\""),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

const DATABASE: Arg =
    Arg::Placeholder("NEW_DATABASE", "set NEW_DATABASE to the name of a new, empty database");

/// The PostgreSQL restore steps, as argument arrays.
pub fn postgres_commands(dump: &str) -> Vec<Vec<Arg>> {
    vec![
        vec![literal("createdb"), DATABASE],
        vec![
            literal("pg_restore"),
            literal("--exit-on-error"),
            literal("--no-owner"),
            literal("--no-privileges"),
            literal("--dbname"),
            DATABASE,
            literal(dump),
        ],
    ]
}

pub fn assertion_command(sql: &str) -> Vec<Arg> {
    ["psql", "-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "--dbname"]
        .map(literal)
        .into_iter()
        .chain([DATABASE, literal("-c"), literal(sql)])
        .collect()
}

pub struct Facts<'a> {
    pub host: &'a str,
    pub source: &'a str,
    pub source_type: &'a str,
    pub captured_at: &'a str,
    pub key: &'a str,
    pub version: Option<&'a str>,
    pub sha256: &'a str,
    pub stored_bytes: u64,
    pub decoded_bytes: u64,
    pub encrypted: bool,
    pub tool: Option<&'a str>,
    pub payload: &'a str,
    pub extensions: &'a [String],
    pub toc_inspected: bool,
    pub toc_truncated: bool,
    pub assertions: &'a [crate::config::Assertion],
    pub newest: bool,
}

pub fn restore_md(f: &Facts) -> String {
    let mut md = String::new();
    let _ = writeln!(md, "# Restore `{}` from `{}`, captured {}\n", f.source, f.host, f.captured_at);
    let version = f.version.map_or(String::new(), |v| format!(", version `{}`", inline(v)));
    let _ = writeln!(
        md,
        "This bundle was prepared from `{}`{version}. Its stored bytes ({} bytes) matched SHA-256 `{}`{}, \
         and the payload decoded completely to `{}` ({} bytes). The capture time is when the source attempt \
         started; it is not a transaction-level point in time.\n",
        f.key,
        f.stored_bytes,
        f.sha256,
        if f.encrypted { " before age decryption" } else { "" },
        f.payload,
        f.decoded_bytes,
    );
    if !f.newest {
        md.push_str(
            "**This is not the newest available backup.** It was selected by the plan's time bound or evidence \
             requirement; see `provenance.json` for the newer captures that were skipped.\n\n",
        );
    }
    md.push_str("Keep this directory private: it contains the decrypted database contents.\n\n");
    if f.source_type != "postgres" {
        let _ = writeln!(
            md,
            "This is a `{}` source. Guided restore covers PostgreSQL only; follow the writer's restore guide \
             for this type using the decoded payload above. No restore of this bundle has been rehearsed.",
            f.source_type
        );
        return md;
    }
    md.push_str(
        "## 1. Choose a new, empty database\n\nNever restore over a live database. Pick a name that does not \
         exist yet; the commands below stop if it is not set.\n\n```sh\nexport NEW_DATABASE=...\n```\n\n\
         Connection settings come from the usual libpq environment (`PGHOST`, `PGPORT`, `PGUSER`) of the \
         machine you restore on; this bundle holds no credentials.\n\n## 2. Create and restore\n\n```sh\n",
    );
    for command in postgres_commands(f.payload) {
        let _ = writeln!(md, "{}", render(&command));
    }
    md.push_str(
        "```\n\n`--no-owner --no-privileges` restores every object owned by the connecting role and skips \
         GRANT/REVOKE: roles, their passwords and memberships are not part of a single-database dump. Create \
         the roles and grants your application needs separately. `--exit-on-error` stops at the first error \
         instead of leaving a partial restore that looks complete.\n\n",
    );
    match f.tool {
        Some(tool) => {
            let _ = writeln!(
                md,
                "The dump was written by `{}`. Use `pg_restore` of the same or a newer major version.\n",
                inline(tool)
            );
        }
        None => md.push_str("The dump's tool version is unknown; use a `pg_restore` at least as new as the server it came from.\n\n"),
    }
    if !f.toc_inspected {
        md.push_str(
            "The archive's table of contents was not inspected (no `pg_restore` was configured).\n\n",
        );
    } else if f.extensions.is_empty() {
        md.push_str("The archive's table of contents lists no extensions.\n\n");
    } else {
        let _ = writeln!(
            md,
            "The archive's table of contents lists these extensions, which must be installable on the target \
             server: {}. See `toc.txt`; inspecting it is less evidence than a restore.\n",
            f.extensions.iter().map(|e| format!("`{}`", inline(e))).collect::<Vec<_>>().join(", ")
        );
    }
    if f.toc_truncated {
        md.push_str("The table of contents was truncated, so this list of extensions may be incomplete.\n\n");
    }
    md.push_str("## 3. Verify\n\n");
    if f.assertions.is_empty() {
        md.push_str("No trusted assertions are configured for this source. Check the restored data against what the application needs before using it.\n");
    } else {
        md.push_str("Each command must print exactly the expected value:\n\n```sh\n");
        for check in f.assertions {
            let _ = writeln!(
                md,
                "# {}: expect {}\n{}",
                check.name,
                quote(&check.expect),
                render(&assertion_command(&check.sql))
            );
        }
        md.push_str("```\n");
    }
    md
}

#[cfg(test)]
mod tests;
