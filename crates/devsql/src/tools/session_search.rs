use multicast::command::{CommandDef, TypedContext, TypedResult};

use crate::codex_index::{CodexIndex, SearchOutput};

#[derive(multicast::Args, serde::Deserialize, serde::Serialize)]
struct Args {
    /// Space-separated literal search terms
    terms: String,
    /// Additional unquoted terms
    more: Option<Vec<String>>,
}

#[derive(multicast::Options, serde::Deserialize, serde::Serialize)]
struct Options {
    /// Search one exact working directory
    cwd: Option<String>,
    /// Codex data directory (defaults to CODEX_HOME or ~/.codex)
    data_dir: Option<String>,
    /// Maximum number of matches (1–100)
    #[multicast(alias = "n", default = 10)]
    limit: u32,
}

pub fn build() -> CommandDef {
    CommandDef::typed::<Args, Options, (), SearchOutput, _, _>(
        "session-search",
        |ctx: TypedContext<Args, Options, ()>| async move {
            let mut terms = vec![ctx.args.terms];
            terms.extend(ctx.args.more.unwrap_or_default());
            let query = terms.join(" ");
            if query.len() > 4096 || !(1..=100).contains(&ctx.options.limit) {
                return TypedResult::error(
                    "SESSION_SEARCH_INPUT",
                    "Use up to 4096 bytes of terms and a limit of 1–100",
                );
            }
            let expression = query
                .split_whitespace()
                .filter(|term| term.chars().any(char::is_alphanumeric))
                .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" OR ");
            if expression.is_empty() {
                return TypedResult::error(
                    "SESSION_SEARCH_INPUT",
                    "Supply at least one searchable term",
                );
            }

            let root = ctx
                .options
                .data_dir
                .map(std::path::PathBuf::from)
                .unwrap_or_else(crate::engine::default_codex_data_dir);
            match CodexIndex::open(&root).and_then(|mut index| {
                index.search(&expression, ctx.options.cwd.as_deref(), ctx.options.limit)
            }) {
                Ok(output) => TypedResult::ok(output),
                Err(error) => TypedResult::error("SESSION_SEARCH_ERROR", error.to_string()),
            }
        },
    )
    .description(
        "Search full local Codex conversation history and return exact source record addresses",
    )
    .args::<Args>()
    .options::<Options>()
    .mcp(multicast::command::McpCommandOptions {
        name: Some("session_search".into()),
        ..super::read_only_mcp()
    })
    .done()
}
