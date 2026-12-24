use super::{OutputFormat, View};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct Footer {
    /// What the footer counts, with its noun: `48 rows`.
    pub counted: String,
    pub elapsed: Duration,
    /// What else there is to say about the result, in the order it is shown.
    pub notes: Vec<String>,
}

impl View<'_> {
    /// The footer in a table; JSON output carries none, so that it stays valid JSON.
    pub fn footer(&self, footer: &Footer) -> String {
        if self.format != OutputFormat::Table {
            return String::new();
        }
        let mut parts = vec![
            footer.counted.clone(),
            DurationText(footer.elapsed).to_string(),
        ];
        parts.extend_from_slice(&footer.notes);
        format!("{}\n", self.theme.muted.apply_to(parts.join(" · ")))
    }
}

pub struct DurationText(pub Duration);

impl std::fmt::Display for DurationText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0 < Duration::from_secs(1) {
            write!(f, "{} ms", self.0.as_millis())
        } else {
            write!(f, "{:.2} s", self.0.as_secs_f64())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{counted, ExecutionStats, ExpandedMode, Theme};

    fn footer_text(footer: Footer) -> String {
        View {
            theme: &Theme::new(false),
            format: OutputFormat::Table,
            expanded: ExpandedMode::Off,
            width: None,
            documents_path: "",
        }
        .footer(&footer)
    }

    #[test]
    fn a_footer_counts_what_was_listed_with_its_time_and_notes() {
        assert_eq!(
            footer_text(Footer {
                counted: counted(48, "row", "rows"),
                elapsed: Duration::from_millis(124),
                notes: vec![
                    "more rows remain".to_string(),
                    ExecutionStats {
                        documents_read: Some(11),
                        read_units: Some(1),
                    }
                    .to_string(),
                ],
            }),
            "48 rows · 124 ms · more rows remain · 11 documents read · 1 read unit\n"
        );
        assert_eq!(
            footer_text(Footer {
                counted: counted(1, "field path", "field paths"),
                elapsed: Duration::from_millis(2_340),
                notes: Vec::new(),
            }),
            "1 field path · 2.34 s\n"
        );
    }
}
