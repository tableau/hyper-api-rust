// Copyright (c) 2026, Salesforce, Inc. All rights reserved.
// SPDX-License-Identifier: Apache-2.0 OR MIT

//! Hyper-lexer-aligned SQL statement splitting, keyword helpers, and query loading.

use std::collections::BTreeSet;
use std::fs;

use crate::config::{CliArgs, EffectiveRunConfig, QueryInclude, SuiteConfig, parse_query_list};
use crate::download::{is_url, resolve_sql_file, url_basename};

pub(crate) fn parse_queries_text(queries_sql: &str) -> Vec<String> {
    queries_sql
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("--"))
        .map(ToString::to_string)
        .collect()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

pub(crate) fn is_comment_only_sql(stmt: &str) -> bool {
    let bytes = stmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b >= 0x80
            && let Some(c) = stmt[i..].chars().next()
            && c.is_whitespace()
        {
            i += c.len_utf8();
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            // Match Hyper's lexer: block comments do not nest; unterminated /* is not comment-only.
            match find_bytes(&bytes[i + 2..], b"*/") {
                Some(rel) => {
                    i = i + 2 + rel + 2;
                    continue;
                }
                None => return false,
            }
        }
        return false;
    }
    true
}

fn skip_sql_string(sql: &str, mut i: usize, escapes: bool) -> usize {
    let bytes = sql.as_bytes();
    while i < bytes.len() {
        let b = bytes[i];
        if escapes && b == b'\\' {
            i += 1;
            if let Some(c) = sql[i..].chars().next() {
                i += c.len_utf8();
            }
            continue;
        }
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn split_sql_statements(sql: &str) -> Vec<String> {
    // Splits on ';' outside '...', E'...', "...", $tag$...$tag$, -- comments, and /* ... */.
    // Follows Hyper's lexer (non-nested block comments, -- ending at \r or \n).
    let bytes = sql.as_bytes();
    let mut stmts = Vec::new();
    let mut stmt_start = 0;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = match find_bytes(&bytes[i + 2..], b"*/") {
                    Some(rel) => i + 2 + rel + 2,
                    None => bytes.len(),
                };
            }
            b'e' | b'E'
                if bytes.get(i + 1) == Some(&b'\'') && (i == 0 || !is_ident_byte(bytes[i - 1])) =>
            {
                i = skip_sql_string(sql, i + 2, true);
            }
            b'\'' => {
                i = skip_sql_string(sql, i + 1, false);
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'$' if (i == 0 || !is_ident_byte(bytes[i - 1]))
                && !bytes.get(i + 1).is_some_and(u8::is_ascii_digit) =>
            {
                if let Some(rel_close) = bytes[i + 1..].iter().position(|&c| c == b'$') {
                    let close = i + 1 + rel_close;
                    let tag = &bytes[i..=close];
                    i = match find_bytes(&bytes[close + 1..], tag) {
                        Some(rel_end) => close + 1 + rel_end + tag.len(),
                        None => bytes.len(),
                    };
                } else {
                    i += 1;
                }
            }
            b';' => {
                let trimmed = sql[stmt_start..i].trim();
                if !trimmed.is_empty() && !is_comment_only_sql(trimmed) {
                    stmts.push(trimmed.to_string());
                }
                i += 1;
                stmt_start = i;
            }
            _ => i += 1,
        }
    }

    let trimmed = sql[stmt_start..].trim();
    if !trimmed.is_empty() && !is_comment_only_sql(trimmed) {
        stmts.push(trimmed.to_string());
    }
    stmts
}

pub(crate) fn first_sql_keyword(stmt: &str) -> String {
    let bytes = stmt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || b == b'(' {
            i += 1;
            continue;
        }
        if b >= 0x80
            && let Some(c) = stmt[i..].chars().next()
            && c.is_whitespace()
        {
            i += c.len_utf8();
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = match find_bytes(&bytes[i + 2..], b"*/") {
                Some(rel) => i + 2 + rel + 2,
                None => bytes.len(),
            };
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            return stmt[start..i].to_ascii_uppercase();
        }
        return String::new();
    }
    String::new()
}

pub(crate) fn prepare_setup_statements(
    suite: &SuiteConfig,
    eff: &EffectiveRunConfig,
    allow_download: bool,
) -> Result<Vec<String>, String> {
    if !suite.setup.inline_sql.is_empty() {
        return Ok(suite.setup.inline_sql.clone());
    }
    if !suite.setup.create_sql.is_empty() {
        let sql_path = resolve_sql_file(
            &suite.setup.create_sql,
            &suite.setup.create_sql_sha256,
            "create.sql",
            &eff.suite_dir,
            &eff.sql_dir,
            allow_download,
            &suite.meta.license_notice,
        )?;
        let content = fs::read_to_string(&sql_path)
            .map_err(|e| format!("failed to read '{}': {e}", sql_path.display()))?;
        return Ok(split_sql_statements(&content));
    }
    Ok(Vec::new())
}

pub(crate) fn unique_query_cache_name(
    spec: &str,
    display_idx: usize,
    used_names: &mut BTreeSet<String>,
) -> String {
    if is_url(spec) {
        let base = url_basename(spec);
        if used_names.insert(base.clone()) {
            return base;
        }
    }
    let primary = format!("q{display_idx}.sql");
    if used_names.insert(primary.clone()) {
        return primary;
    }
    let mut n = 2_usize;
    loop {
        let candidate = format!("q{display_idx}_{n}.sql");
        if used_names.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

pub(crate) fn load_selected_queries(
    suite: &SuiteConfig,
    cli: &CliArgs,
    eff: &mut EffectiveRunConfig,
) -> Result<Vec<(usize, String)>, String> {
    let all_queries = if !suite.queries.inline.is_empty() {
        suite.queries.inline.clone()
    } else if !suite.queries.files.is_empty() {
        let mut qs = Vec::with_capacity(suite.queries.files.len());
        let mut used_names = BTreeSet::new();
        for (i, spec) in suite.queries.files.iter().enumerate() {
            let expected_sha = suite.queries.files_sha256.get(i).map_or("", String::as_str);
            let default_name = unique_query_cache_name(spec, eff.index_base + i, &mut used_names);
            let qpath = resolve_sql_file(
                spec,
                expected_sha,
                &default_name,
                &eff.suite_dir,
                &eff.sql_dir,
                cli.download,
                &suite.meta.license_notice,
            )?;
            let content = fs::read_to_string(&qpath)
                .map_err(|e| format!("failed to read '{}': {e}", qpath.display()))?;
            let trimmed = content.trim();
            if trimmed.is_empty() {
                return Err(format!("query file is empty: {}", qpath.display()));
            }
            qs.push(trimmed.to_string());
        }
        qs
    } else {
        let qpath = resolve_sql_file(
            &suite.queries.source,
            &suite.queries.source_sha256,
            "queries.sql",
            &eff.suite_dir,
            &eff.sql_dir,
            cli.download,
            &suite.meta.license_notice,
        )?;
        let content = fs::read_to_string(&qpath)
            .map_err(|e| format!("failed to read '{}': {e}", qpath.display()))?;
        let use_semicolon = suite
            .queries
            .format
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case("semicolon"));
        if use_semicolon {
            split_sql_statements(&content)
        } else {
            parse_queries_text(&content)
        }
    };
    if all_queries.is_empty() {
        return Err("loaded query list is empty".to_string());
    }

    let max_query_num = eff.index_base + all_queries.len() - 1;
    for k in suite.queries.categories.keys() {
        if let Ok(num) = k.parse::<usize>()
            && num > max_query_num
        {
            return Err(format!(
                "[queries.categories] key {num} out of bounds ({}..={max_query_num})",
                eff.index_base
            ));
        }
    }
    for k in suite.queries.expected.keys() {
        if let Ok(num) = k.parse::<usize>()
            && num > max_query_num
        {
            return Err(format!(
                "[queries.expected] key {num} out of bounds ({}..={max_query_num})",
                eff.index_base
            ));
        }
    }

    let selected_nums: Vec<usize> = if let Some(spec) = &cli.queries_override {
        parse_query_list(spec, all_queries.len(), eff.index_base)?
    } else {
        match &suite.queries.include {
            QueryInclude::All => (eff.index_base..eff.index_base + all_queries.len()).collect(),
            QueryInclude::List(list) => {
                if list.is_empty() {
                    return Err("[queries].include array must not be empty".to_string());
                }
                let max_num = eff.index_base + all_queries.len() - 1;
                let mut seen = BTreeSet::new();
                for &num in list {
                    if num < eff.index_base || num > max_num {
                        return Err(format!(
                            "[queries].include value {num} out of bounds ({}..={max_num})",
                            eff.index_base
                        ));
                    }
                    if !seen.insert(num) {
                        return Err(format!(
                            "[queries].include contains duplicate query number {num}"
                        ));
                    }
                }
                list.clone()
            }
        }
    };

    if selected_nums.len() < all_queries.len() {
        eff.official_effective = false;
        eff.unofficial_reasons.push(format!(
            "subset {}/{} queries",
            selected_nums.len(),
            all_queries.len()
        ));
    }

    let out = selected_nums
        .into_iter()
        .map(|num| (num, all_queries[num - eff.index_base].clone()))
        .collect();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_sql_handles_quotes_comments_and_dollar_quotes() {
        assert_eq!(
            split_sql_statements("SELECT 'a;b'; SELECT E'it\\'s;here';"),
            vec!["SELECT 'a;b'", "SELECT E'it\\'s;here'"]
        );
        assert_eq!(
            split_sql_statements("SELECT $$a;b$$; SELECT $tag$it's;here$tag$; SELECT $1;"),
            vec!["SELECT $$a;b$$", "SELECT $tag$it's;here$tag$", "SELECT $1"]
        );
        // Hyper block comments do not nest; text after first */ is live SQL.
        assert_eq!(
            split_sql_statements("/* a /* b */ SELECT 1;"),
            vec!["/* a /* b */ SELECT 1"]
        );
        // Unterminated block comment is preserved rather than silently dropped.
        assert_eq!(
            split_sql_statements("/* header * SELECT 1;"),
            vec!["/* header * SELECT 1;"]
        );
        // CR-terminated line comments end at \r.
        assert_eq!(
            split_sql_statements("-- note\rSELECT 1;\n  ;  -- trailing only"),
            vec!["-- note\rSELECT 1"]
        );
    }

    #[test]
    fn is_comment_only_handles_unterminated_block_comment() {
        assert!(is_comment_only_sql("  -- hi\n /* ok */  "));
        assert!(is_comment_only_sql("-- hi\r"));
        assert!(!is_comment_only_sql("/* unterminated"));
        assert!(!is_comment_only_sql("/* ok */ SELECT 1"));
    }

    #[test]
    fn first_sql_keyword_skips_comments_and_parens() {
        assert_eq!(
            first_sql_keyword("-- lead\r/* c */ (SELECT 1) UNION (SELECT 2)"),
            "SELECT"
        );
        assert_eq!(first_sql_keyword("/* a /* b */ DROP TABLE x"), "DROP");
        assert_eq!(first_sql_keyword("   -- only comment"), "");
    }

    #[test]
    fn unique_query_cache_name_avoids_collisions() {
        let mut used = BTreeSet::new();
        let n1 = unique_query_cache_name("https://example.com/v1/q2.sql", 1, &mut used);
        let n2 = unique_query_cache_name("https://example.com/v2/q2.sql", 2, &mut used);
        let n3 = unique_query_cache_name("https://example.com/v3/q2.sql", 2, &mut used);
        assert_eq!(n1, "q2.sql");
        assert_eq!(n2, "q2_2.sql");
        assert_eq!(n3, "q2_3.sql");
    }
}
