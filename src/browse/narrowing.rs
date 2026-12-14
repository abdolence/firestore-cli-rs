//! The text a list of names narrows to, typed on one line after `/`.

use super::editor::{LineEdit, LineEditor};

/// What a list of names narrows to: the names that contain the text typed, in either case. The
/// list holds the narrowing while it is typed and after, until it is cleared.
#[derive(Debug)]
pub struct Narrowing {
    line: LineEditor,
    typing: bool,
}

impl Narrowing {
    /// A narrowing with no text yet, being typed.
    pub fn start() -> Self {
        Self {
            line: LineEditor::from(""),
            typing: true,
        }
    }

    /// Whether `name` is one of the names the text narrows to. Every name is, while the text is
    /// empty.
    pub fn admits(&self, name: &str) -> bool {
        name.to_lowercase().contains(&self.text().to_lowercase())
    }

    pub fn apply(&mut self, edit: LineEdit) {
        self.line.apply(edit);
    }

    pub fn paste(&mut self, pasted: &str) {
        self.line.paste(pasted);
    }

    pub fn text(&self) -> &str {
        self.line.text()
    }

    pub fn line(&self) -> &LineEditor {
        &self.line
    }

    /// Whether the keys edit the text, rather than move through the names it leaves.
    pub fn is_typing(&self) -> bool {
        self.typing
    }

    pub fn resume_typing(&mut self) {
        self.typing = true;
    }

    pub fn stop_typing(&mut self) {
        self.typing = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> Narrowing {
        let mut narrowing = Narrowing::start();
        narrowing.paste(text);
        narrowing
    }

    #[test]
    fn a_name_is_admitted_when_it_contains_the_text_in_either_case() {
        let narrowing = typed("oOk");

        assert!(narrowing.admits("Bookshelves"));
        assert!(narrowing.admits("BOOKS"));
        assert!(!narrowing.admits("orders"));
    }

    #[test]
    fn every_name_is_admitted_while_the_text_is_empty() {
        assert!(Narrowing::start().admits("books"));
    }

    #[test]
    fn letters_with_a_case_of_their_own_match_across_it() {
        assert!(typed("ÉCOLE").admits("école"));
    }
}
