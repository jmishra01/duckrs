//! The pintail SQL parser: a port of DuckDB's PEG parser (`duckdb/src/parser/peg`).
//!
//! It tokenizes SQL, then matches DuckDB's own grammar (vendored from the baseline commit in
//! `grammar/`) to produce a parse tree, which the transformer turns into the AST ([`ast`]).
//! The transformer covers SELECT statements so far.

pub mod ast;
pub mod autocomplete;
pub mod grammar;
pub mod keywords;
pub mod matcher;
mod pool;
pub mod sql_formatter;
pub mod tokenizer;
pub mod transformer;
pub mod unicode;

pub use grammar::Grammar;
pub use matcher::{ParseNode, TerminalValue};

use matcher::Matcher;
use pintail_common::{Error, ErrorKind, Result};
use std::sync::Arc;
use tokenizer::{Token, TokenType};

/// One parsed statement: its parse tree and the tokens it refers to.
#[derive(Debug, Clone)]
pub struct ParsedStatement {
    pub tree: Arc<ParseNode>,
    pub tokens: Arc<Vec<Token>>,
}

/// Parses SQL text into one parse tree per statement.
pub fn parse(sql: &str) -> Result<Vec<ParsedStatement>> {
    let sql = sql.to_string();
    let (tokens, trees) = pool::run(move || parse_on_this_thread(&sql))??;
    let tokens = Arc::new(tokens);
    Ok(trees
        .into_iter()
        .map(|tree| ParsedStatement {
            tree,
            tokens: tokens.clone(),
        })
        .collect())
}

/// Parses SQL text into one AST statement per statement.
pub fn parse_ast(sql: &str) -> Result<Vec<ast::Statement>> {
    parse_ast_with(sql, &ParserOptions::default())
}

/// Settings that change how SQL is parsed (`ParserOptions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParserOptions {
    /// `max_expression_depth`: how deep expression trees may nest.
    pub max_expression_depth: usize,
    /// `integer_division`: `/` divides integers as `//` does.
    pub integer_division: bool,
    /// `regex_match_operator_semantics = full`: `~` and friends match the whole string.
    pub regex_full_match: bool,
    /// `preserve_identifier_case` (`IdentifierCaseMode`): how unquoted identifiers are folded.
    pub identifier_case: matcher::IdentifierCase,
}

impl Default for ParserOptions {
    fn default() -> Self {
        Self {
            max_expression_depth: transformer::DEFAULT_MAX_EXPRESSION_DEPTH,
            integer_division: false,
            regex_full_match: false,
            identifier_case: matcher::IdentifierCase::Preserve,
        }
    }
}

/// [`parse_ast`] with explicit options.
pub fn parse_ast_with(sql: &str, options: &ParserOptions) -> Result<Vec<ast::Statement>> {
    let sql = sql.to_string();
    let options = options.clone();
    pool::run(move || {
        let (tokens, trees) = parse_on_this_thread_with(&sql, &options)?;
        let mut transformer = transformer::Transformer::new(Grammar::duckdb());
        transformer.token_offsets = tokens.iter().map(|t| t.offset).collect();
        transformer.token_ends = tokens.iter().map(|t| t.offset + t.text.len()).collect();
        transformer.max_expression_depth = options.max_expression_depth;
        transformer.integer_division = options.integer_division;
        transformer.regex_full_match = options.regex_full_match;
        trees.iter().map(|tree| transformer.top_level_statement(tree)).collect()
    })?
}

/// [`parse_ast_with`], with the text of each statement (`SQLStatement::query`): from where it
/// starts to where the next one does, or to the end of the SQL for the last one.
pub fn parse_ast_with_text(sql: &str, options: &ParserOptions) -> Result<Vec<(ast::Statement, String)>> {
    let sql = sql.to_string();
    let options = options.clone();
    pool::run(move || {
        let (text, tokens, trees, starts) = parse_statements(&sql, &options)?;
        let mut transformer = transformer::Transformer::new(Grammar::duckdb());
        transformer.token_offsets = tokens.iter().map(|t| t.offset).collect();
        transformer.token_ends = tokens.iter().map(|t| t.offset + t.text.len()).collect();
        transformer.max_expression_depth = options.max_expression_depth;
        transformer.integer_division = options.integer_division;
        transformer.regex_full_match = options.regex_full_match;
        trees
            .iter()
            .enumerate()
            .map(|(i, tree)| {
                let end = starts.get(i + 1).copied().unwrap_or(text.len());
                let statement = transformer.top_level_statement(tree)?;
                Ok((statement, text[starts[i]..end].to_string()))
            })
            .collect()
    })?
}

/// Parses on the current thread (which must have a large enough stack).
pub fn parse_on_this_thread(sql: &str) -> Result<(Vec<Token>, Vec<Arc<ParseNode>>)> {
    parse_on_this_thread_with(sql, &ParserOptions::default())
}

/// [`parse_on_this_thread`] with explicit options.
pub fn parse_on_this_thread_with(sql: &str, options: &ParserOptions) -> Result<(Vec<Token>, Vec<Arc<ParseNode>>)> {
    let (_, tokens, statements, _) = parse_statements(sql, options)?;
    Ok((tokens, statements))
}

/// The statements of `sql` and the offset each starts at, in the text they were parsed from.
type ParsedStatements = (String, Vec<Token>, Vec<Arc<ParseNode>>, Vec<usize>);

fn parse_statements(sql: &str, options: &ParserOptions) -> Result<ParsedStatements> {
    let stripped = unicode::strip_unicode_spaces(sql);
    let text = stripped.unwrap_or_else(|| sql.to_string());
    let tokens = tokenizer::tokenize(&text)?;
    let grammar = Grammar::duckdb();
    let statement = grammar.rule("Statement").expect("the grammar has a Statement rule");
    let mut matcher = Matcher::new(grammar, &tokens);
    matcher.identifier_case = options.identifier_case;
    let mut statements = Vec::new();
    let mut starts = Vec::new();
    let mut pos = 0;
    // Program <- TopLevelStatement*;  TopLevelStatement <- Statement? (';'+ / EndOfInput)
    loop {
        let end = match matcher.match_rule(statement, pos) {
            Some((end, tree)) => {
                statements.push(tree);
                starts.push(tokens[pos].offset);
                end
            }
            None => pos,
        };
        match tokens[end].token_type {
            TokenType::Terminator => {
                pos = end;
                while tokens[pos].token_type == TokenType::Terminator {
                    pos += 1;
                }
                if tokens[pos].token_type == TokenType::EndOfInput {
                    break;
                }
            }
            TokenType::EndOfInput => break,
            _ if matcher.depth_exceeded => {
                return Err(Error::new(
                    ErrorKind::Parser,
                    format!(
                        "Max expression depth limit of {} exceeded. Use \"SET max_expression_depth TO x\" to \
                         increase the maximum expression depth.",
                        options.max_expression_depth
                    ),
                ));
            }
            _ => {
                let position = matcher.max_position.max(end);
                let position = missing_comma_position(&text, &tokens, pos, position);
                return Err(syntax_error(&tokens, position));
            }
        }
    }
    Ok((text, tokens, statements, starts))
}

/// Where `check_peg_parser` stopped: the token it got to and the text of every token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecognizeFailure {
    /// Index of the token the program matcher got to.
    pub position: usize,
    /// The tokens, with `""` for the end of input.
    pub tokens: Vec<String>,
}

/// `CheckPEGParserBind`: matches `Program <- TopLevelStatement*` in recognize-only mode. A
/// statement that does not end at `;` or the end of input stops the repeat at its first token.
/// Input the tokenizer rejects is not checked.
pub fn recognize(sql: &str) -> std::result::Result<(), RecognizeFailure> {
    let sql = sql.to_string();
    pool::run(move || recognize_on_this_thread(&sql)).unwrap_or(Ok(()))
}

fn recognize_on_this_thread(sql: &str) -> std::result::Result<(), RecognizeFailure> {
    let text = unicode::strip_unicode_spaces(sql).unwrap_or_else(|| sql.to_string());
    let Ok(tokens) = tokenizer::tokenize(&text) else {
        return Ok(());
    };
    let grammar = Grammar::duckdb();
    let statement = grammar.rule("Statement").expect("the grammar has a Statement rule");
    let mut matcher = Matcher::new(grammar, &tokens);
    let mut pos = 0;
    loop {
        let end = matcher.match_rule(statement, pos).map_or(pos, |(end, _)| end);
        match tokens[end].token_type {
            TokenType::Terminator => {
                pos = end;
                while tokens[pos].token_type == TokenType::Terminator {
                    pos += 1;
                }
            }
            TokenType::EndOfInput => return Ok(()),
            _ => break,
        }
    }
    Err(RecognizeFailure {
        position: pos,
        tokens: tokens
            .iter()
            .map(|t| match t.token_type {
                TokenType::EndOfInput => String::new(),
                _ => t.text.clone(),
            })
            .collect(),
    })
}

/// The first half of `GenerateAutoCompleteSuggestions`: what the grammar expects at the end of
/// `sql`, and the unfinished word there. Nothing is suggested where the input ends in a comment.
pub fn completion_suggestions(sql: &str) -> Option<(Vec<matcher::MatcherSuggestion>, tokenizer::CompletionPrefix)> {
    let sql = sql.to_string();
    pool::run(move || completion_on_this_thread(&sql)).ok().flatten()
}

fn completion_on_this_thread(sql: &str) -> Option<(Vec<matcher::MatcherSuggestion>, tokenizer::CompletionPrefix)> {
    let text = unicode::strip_unicode_spaces(sql).unwrap_or_else(|| sql.to_string());
    let (tokens, prefix) = tokenizer::tokenize_for_completion(&text)?;
    if prefix.in_string {
        let suggestion = matcher::MatcherSuggestion::new(matcher::SuggestionState::FileName);
        return Some((vec![suggestion], prefix));
    }
    let grammar = Grammar::duckdb();
    let program = grammar.rule("Program").expect("the grammar has a Program rule");
    let mut matcher = Matcher::new(grammar, &tokens);
    matcher.cursor = Some(tokens.len() - 1);
    matcher.match_rule(program, 0);
    Some((matcher.suggestions, prefix))
}

/// `GenerateTokens` of `sql_tokenize`: each token's offset, type and text. The grammar names the
/// kind of each identifier it matches, up to the first comment.
pub fn highlight_tokens(sql: &str) -> Vec<(usize, &'static str, String)> {
    let sql = sql.to_string();
    pool::run(move || highlight_on_this_thread(&sql)).unwrap_or_default()
}

fn highlight_on_this_thread(sql: &str) -> Vec<(usize, &'static str, String)> {
    use matcher::SuggestionState as S;
    let tokens = tokenizer::tokenize_for_highlight(sql);
    let mut matched: Vec<Token> = tokens
        .iter()
        .take_while(|t| !matches!(t.token_type, TokenType::Comment | TokenType::EndOfInput))
        .cloned()
        .collect();
    matched.push(Token {
        token_type: TokenType::EndOfInput,
        text: String::new(),
        offset: sql.len(),
        preceded_by_newline: false,
        preceded_by_block_comment: false,
    });
    let grammar = Grammar::duckdb();
    let program = grammar.rule("Program").expect("the grammar has a Program rule");
    let mut matcher = Matcher::new(grammar, &matched);
    matcher.annotations = Some(vec![None; matched.len()]);
    matcher.match_rule(program, 0);
    let annotations = matcher.annotations.take().unwrap_or_default();
    tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| t.token_type != TokenType::EndOfInput)
        .map(|(i, t)| {
            let kind = match annotations.get(i).copied().flatten() {
                Some(S::CatalogName) => "CATALOG_NAME",
                Some(S::SchemaName) => "SCHEMA_NAME",
                Some(S::TableName) => "TABLE_NAME",
                Some(S::TypeName) => "TYPE_NAME",
                Some(S::ColumnName) => "COLUMN_NAME",
                Some(S::ScalarFunctionName) => "SCALAR_FUNCTION",
                Some(S::TableFunctionName) => "TABLE_FUNCTION",
                Some(S::PragmaName) => "PRAGMA_FUNCTION",
                Some(S::SettingName) => "SETTING_NAME",
                Some(_) => "IDENTIFIER",
                None => match t.token_type {
                    TokenType::Keyword => "KEYWORD",
                    TokenType::StringLiteral => "STRING_LITERAL",
                    TokenType::NumberLiteral => "NUMBER_LITERAL",
                    TokenType::Operator => "OPERATOR",
                    TokenType::Identifier => "IDENTIFIER",
                    TokenType::Terminator => "TERMINATOR",
                    TokenType::Comment => "COMMENT",
                    TokenType::EndOfInput => "END_OF_INPUT",
                },
            };
            (t.offset, kind, t.text.clone())
        })
        .collect()
}

/// Whether the statement at the start of `text` parses up to its end.
fn statement_parses(text: &str) -> bool {
    let Ok(tokens) = tokenizer::tokenize(text) else {
        return false;
    };
    let grammar = Grammar::duckdb();
    let statement = grammar.rule("Statement").expect("the grammar has a Statement rule");
    let mut matcher = Matcher::new(grammar, &tokens);
    matcher
        .match_rule(statement, 0)
        .is_some_and(|(end, _)| matches!(tokens[end].token_type, TokenType::Terminator | TokenType::EndOfInput))
}

/// `PEGSyntaxError::Create` / `FindMissingToken`: where a missing token is to be reported. A
/// forgotten comma or closing bracket is the most common cause, so punctuation that repairs the
/// statement at the failure keeps it there; a comma may also be missing one token earlier, when
/// the word before the failure was taken as an alias.
fn missing_comma_position(text: &str, tokens: &[Token], start: usize, error: usize) -> usize {
    let Some(error_token) = tokens.get(error) else {
        return error;
    };
    if error <= start || tokens[start].offset > error_token.offset {
        return error;
    }
    let statement = &text[tokens[start].offset..];
    let inserted = |at: usize, what: &str| {
        let at = at - tokens[start].offset;
        format!("{} {what} {}", &statement[..at], &statement[at..])
    };
    let error_offset = if error_token.token_type == TokenType::EndOfInput {
        text.len()
    } else {
        error_token.offset
    };
    if [",", ")", "]", "}"]
        .iter()
        .any(|p| statement_parses(&inserted(error_offset, p)))
    {
        return error;
    }
    let previous = &tokens[error - 1];
    let is_word = previous.token_type == TokenType::Identifier
        || (previous.token_type == TokenType::Keyword && !keywords::is_keyword(&previous.text));
    if is_word && statement_parses(&inserted(previous.offset, ",")) {
        return error - 1;
    }
    error
}

/// `syntax error at or near "..."` at the furthest token the matcher reached.
fn syntax_error(tokens: &[Token], position: usize) -> Error {
    let message = match tokens.get(position) {
        Some(t) if t.token_type != TokenType::EndOfInput => format!("syntax error at or near \"{}\"", t.text),
        _ => "syntax error at end of input".to_string(),
    };
    let error = Error::new(ErrorKind::Parser, message);
    // `QueryLocation(token.offset, token.length)`; at the end of input, the last token, as the end has no text
    let at_end = tokens
        .get(position)
        .is_none_or(|t| t.token_type == TokenType::EndOfInput);
    let report = if at_end && position > 0 { position - 1 } else { position };
    match tokens.get(report.min(tokens.len().saturating_sub(1))) {
        Some(token) if token.token_type != TokenType::EndOfInput => error.with_location(token.offset, token.text.len()),
        Some(token) => error.with_position(token.offset),
        None => error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_statements() {
        assert_eq!(parse("SELECT 42").unwrap().len(), 1);
        assert_eq!(parse("SELECT 1; SELECT 2;;").unwrap().len(), 2);
        assert_eq!(parse("").unwrap().len(), 0);
        assert_eq!(parse(";").unwrap().len(), 0);
        let ok = [
            "SELECT a, b + 1 AS c FROM t WHERE x > 5 GROUP BY ALL ORDER BY 1 DESC LIMIT 10",
            "FROM tbl SELECT *",
            "CREATE TABLE t (i INTEGER PRIMARY KEY, s VARCHAR DEFAULT 'x', d DECIMAL(10, 2))",
            "INSERT INTO t VALUES (1, 'a'), (2, NULL)",
            "WITH RECURSIVE r AS (SELECT 1 AS x UNION ALL SELECT x + 1 FROM r WHERE x < 10) SELECT * FROM r",
            "SELECT [1, 2, 3][2], {'a': 1}.a, list_transform([1, 2], x -> x * 2)",
            "SELECT CAST('1' AS INTEGER), '2'::BIGINT, INTERVAL '1 day', DATE '1992-01-01'",
            "SELECT * EXCLUDE (a) REPLACE (b + 1 AS b) FROM t",
            "PIVOT t ON year USING sum(x)",
            "UPDATE t SET a = 1 WHERE b IN (SELECT c FROM u)",
            "COPY t TO 'out.csv' (HEADER, DELIMITER ',')",
            "SELECT \"Quoted\", `bt` FROM 'data/file.csv'",
            "SELECT 'a'\n'b'",
        ];
        for sql in ok {
            if let Err(e) = parse(sql) {
                panic!("{sql}: {e}");
            }
        }
    }

    #[test]
    fn syntax_errors_match_duckdb() {
        assert_eq!(
            parse("SELEC 1").unwrap_err().to_string(),
            "Parser Error: syntax error at or near \"SELEC\""
        );
        assert_eq!(
            parse("SELECT 1 +").unwrap_err().to_string(),
            "Parser Error: syntax error at end of input"
        );
        assert_eq!(
            parse("SELECT * FROM t WHERE").unwrap_err().to_string(),
            "Parser Error: syntax error at end of input"
        );
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let depth = 2000;
        let sql = format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth));
        // Either outcome is fine; it must not crash.
        let _ = parse(&sql);
    }
}
