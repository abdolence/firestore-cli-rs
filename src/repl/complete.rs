use super::SQL_KEYWORDS;
use crate::meta::META_COMMANDS;
use crate::session::{SharedVocabulary, Vocabulary};
use firestore::FirestoreSqlFieldName;
use reedline::{Completer, CompletionResult, Span, Suggestion};
use std::collections::BTreeSet;

const COLLECTION_KEYWORDS: &[&str] = &["FROM", "JOIN", "INTO", "UPDATE", "COLLECTION"];

pub struct SqlCompleter {
    vocabulary: SharedVocabulary,
}

impl Vocabulary {
    /// The IDs that the first argument of `command` completes from. Such an argument is an ID
    /// taken as it is, with no SQL quoting.
    fn ids_for(&self, command: &str) -> Option<&BTreeSet<String>> {
        match command {
            "\\d" | "\\browse" => Some(&self.collections),
            "\\c" => Some(&self.databases),
            _ => None,
        }
    }
}

impl SqlCompleter {
    pub fn new(vocabulary: SharedVocabulary) -> Self {
        Self { vocabulary }
    }

    /// Where the word at the end of `line` starts, and what can stand there.
    fn word_and_candidates(&self, line: &str) -> (usize, Vec<String>) {
        let Ok(vocabulary) = self.vocabulary.lock() else {
            return (line.len(), Vec::new());
        };
        // An ID may hold `(` or `,`, so an argument that is one starts after whitespace alone.
        let after_space = after_last(line, char::is_whitespace);
        let start = if vocabulary.ids_for(line[..after_space].trim()).is_some() {
            after_space
        } else {
            after_last(line, |c| {
                c.is_whitespace() || matches!(c, ',' | '(' | ')' | '=' | '<' | '>')
            })
        };
        let (before_word, word) = line.split_at(start);
        let before_word = before_word.trim_end();
        if before_word.is_empty() && word.starts_with('\\') {
            let commands = META_COMMANDS
                .iter()
                .map(|command| command.name().to_string())
                .collect();
            return (start, commands);
        }
        let previous = before_word
            .rsplit(|c: char| c.is_whitespace() || c == ',' || c == '(')
            .next()
            .unwrap_or_default();
        if let Some(ids) = vocabulary.ids_for(previous) {
            return (start, ids.iter().cloned().collect());
        }
        let previous = previous.to_ascii_uppercase();
        // After the ON of a join a field belongs; after that of CREATE INDEX a collection does.
        let creates_index =
            previous == "ON" && line.trim_start().to_ascii_uppercase().starts_with("CREATE");
        let candidates = if creates_index || COLLECTION_KEYWORDS.contains(&previous.as_str()) {
            vocabulary
                .collections
                .iter()
                .map(|id| FirestoreSqlFieldName::from(id.as_str()).to_string())
                .collect()
        } else {
            SQL_KEYWORDS
                .iter()
                .map(ToString::to_string)
                .chain(
                    vocabulary
                        .fields
                        .iter()
                        .map(|field| FirestoreSqlFieldName::from(field.as_str()).to_string()),
                )
                .collect()
        };
        (start, candidates)
    }
}

/// The byte offset just after the last character of `line` that `is_separator` accepts, or 0 when
/// there is none. A separator may take several bytes, such as a no-break space.
fn after_last(line: &str, is_separator: impl Fn(char) -> bool) -> usize {
    line.char_indices()
        .rev()
        .find(|&(_, c)| is_separator(c))
        .map_or(0, |(position, c)| position + c.len_utf8())
}

impl Completer for SqlCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> CompletionResult {
        let line = &line[..pos];
        let (start, candidates) = self.word_and_candidates(line);
        let word = &line[start..];
        let prefix = word.trim_start_matches('`').to_ascii_lowercase();
        let suggestions: Vec<Suggestion> = candidates
            .into_iter()
            .filter(|candidate| {
                candidate
                    .trim_start_matches('`')
                    .to_ascii_lowercase()
                    .starts_with(&prefix)
            })
            .map(|value| Suggestion {
                value,
                display_override: None,
                description: None,
                style: None,
                extra: None,
                span: Span::new(start, pos),
                append_whitespace: true,
                match_indices: None,
            })
            .collect();
        CompletionResult::fresh(suggestions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn completions(line: &str) -> Vec<String> {
        let vocabulary = Vocabulary {
            collections: ["books", "order-lines"].map(String::from).into(),
            databases: ["(default)", "orders-eu"].map(String::from).into(),
            fields: ["rating", "title"].map(String::from).into(),
        };
        SqlCompleter::new(Arc::new(Mutex::new(vocabulary)))
            .complete(line, line.len())
            .suggestions()
            .iter()
            .map(|suggestion| suggestion.value.clone())
            .collect()
    }

    #[test]
    fn the_word_before_the_cursor_completes_from_what_can_stand_there() {
        assert_eq!(
            completions("SELECT * FROM "),
            vec!["books", "`order-lines`"]
        );
        assert_eq!(completions("SELECT * FROM `ord"), vec!["`order-lines`"]);
        assert_eq!(completions("SELECT ti"), vec!["title"]);
        assert_eq!(completions("SELECT title FR"), vec!["FROM"]);
        assert_eq!(completions("\\ti"), vec!["\\timing"]);
        assert_eq!(completions("\\d bo"), vec!["books"]);
        assert_eq!(completions("\\d ord"), vec!["order-lines"]);
    }

    #[test]
    fn browse_completes_the_collection_id_as_it_is() {
        assert_eq!(completions("\\browse bo"), vec!["books"]);
        assert_eq!(completions("\\browse ord"), vec!["order-lines"]);
        assert_eq!(completions("\\browse books ORD"), vec!["ORDER"]);
    }

    #[test]
    fn connect_completes_the_database_id_as_it_is() {
        assert_eq!(completions("\\c "), vec!["(default)", "orders-eu"]);
        assert_eq!(completions("\\c or"), vec!["orders-eu"]);
        assert_eq!(completions("\\c (d"), vec!["(default)"]);
    }

    #[test]
    fn a_command_the_parser_refuses_completes_no_ids() {
        assert!(completions("\\D bo").is_empty());
        assert!(completions("\\BROWSE bo").is_empty());
        assert!(completions("\\C orders-").is_empty());
    }

    #[test]
    fn a_word_after_whitespace_of_several_bytes_completes_as_after_a_space() {
        assert_eq!(completions("\\c\u{a0}or"), vec!["orders-eu"]);
        assert_eq!(completions("SELECT * FROM\u{a0}bo"), vec!["books"]);
        assert_eq!(completions("SELECT (\u{a0}ti"), vec!["title"]);
    }

    #[test]
    fn on_completes_collections_only_after_create_index() {
        assert_eq!(
            completions("CREATE INDEX ON "),
            vec!["books", "`order-lines`"]
        );
        let after_join = completions("SELECT * FROM books JOIN authors ON ");
        assert!(!after_join.contains(&"books".to_string()));
        assert!(after_join.contains(&"title".to_string()));
    }
}
