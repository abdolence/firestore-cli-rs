use ratatui::style::Stylize;
use ratatui::text::{Line, Span};

/// The keys of one place of the browser, and what each does there.
pub(super) struct HelpSection {
    title: &'static str,
    /// The keys, and what they do.
    keys: &'static [(&'static str, &'static str)],
}

const HELP_INDENT: usize = 2;

/// The widest the help gets, so that its longer lines wrap rather than run across a wide
/// terminal.
const HELP_MAX_WIDTH: usize = 80;

/// The columns the widest line of the help takes, at most [`HELP_MAX_WIDTH`].
pub(super) fn help_width(sections: &'static [HelpSection]) -> usize {
    let action_column = action_column(sections);
    keys(sections)
        .map(|(_, action)| action_column + Span::from(*action).width())
        .max()
        .unwrap_or_default()
        .min(HELP_MAX_WIDTH)
}

/// The lines of the help in `width` columns, an action that wraps going on under itself.
pub(super) fn help_lines(sections: &'static [HelpSection], width: usize) -> Vec<Line<'static>> {
    let action_column = action_column(sections);
    let key_width = action_column - HELP_INDENT;
    let indent = " ".repeat(action_column);
    let options = textwrap::Options::new(width).subsequent_indent(&indent);
    let mut lines = Vec::new();
    for (position, section) in sections.iter().enumerate() {
        if position > 0 {
            lines.push(Line::default());
        }
        lines.push(Line::from(section.title).bold());
        for (keys, action) in section.keys {
            let line = format!("{:HELP_INDENT$}{keys:<key_width$}{action}", "");
            lines.extend(
                textwrap::wrap(&line, &options)
                    .into_iter()
                    .map(|wrapped| Line::from(wrapped.into_owned())),
            );
        }
    }
    lines
}

fn keys(
    sections: &'static [HelpSection],
) -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    sections.iter().flat_map(|section| section.keys)
}

/// The column the actions start at, two after the longest keys.
fn action_column(sections: &'static [HelpSection]) -> usize {
    let widest = keys(sections)
        .map(|(keys, _)| Span::from(*keys).width())
        .max()
        .unwrap_or_default();
    HELP_INDENT + widest + 2
}

pub(super) const LIST_HELP_SECTIONS: &[HelpSection] = &[
    HelpSection {
        title: "Lists of databases and collections",
        keys: &[
            ("↑ ↓  k j", "move the cursor"),
            ("PgUp PgDn", "move a page"),
            ("Ctrl-U Ctrl-D", "move half a page"),
            ("g G  Home End", "go to the first or the last row"),
            ("→ l  Enter", "open the database or the collection under the cursor"),
            ("← h", "from the collections, go up to the databases; the databases are the top"),
            ("Esc  Backspace", "drop the narrowing, else as ← h"),
            ("/", "narrow the list to the names that contain what is typed, in either case"),
            ("r", "list again, keeping the rows until the new ones arrive"),
            ("Ctrl-G", "show the whole error of a listing or of an opening that failed"),
            ("?", "show these keys"),
            ("Ctrl-C", "stop waiting for Firestore, else close the popup, else drop the narrowing being typed, else quit"),
            ("q", "quit"),
        ],
    },
    HelpSection {
        title: "Narrowing",
        keys: &[
            ("↑ ↓", "move through the matches"),
            ("Enter", "keep the narrowing and give the keys back to the list"),
            ("Esc", "drop the narrowing"),
            ("other keys", "edit the text as in the filter editor"),
        ],
    },
    HelpSection {
        title: "Popup",
        keys: &[
            ("↑ ↓  k j", "scroll a line"),
            ("Esc", "close the popup"),
        ],
    },
];

pub(super) const HELP_SECTIONS: &[HelpSection] = &[
    HelpSection {
        title: "Documents and tree",
        keys: &[
            ("↑ ↓  k j", "move the cursor"),
            ("PgUp PgDn", "move a page"),
            ("Ctrl-U Ctrl-D", "move half a page"),
            ("g G  Home End", "go to the first or the last row"),
            ("→ l", "open the map, array or subcollection; from the documents, go to the tree"),
            ("Enter", "show the value whole, or open what → opens"),
            ("Space", "open or close the map, array or subcollections"),
            ("← h", "close the map or array, or go to the one it is in; from the top of the tree, go to the documents; from the documents, go up a level"),
            ("Tab", "switch between the documents and the tree"),
            ("/", "edit the filter"),
            ("f", "open the editor with a filter on the value under the cursor, WHERE <path> = <value>"),
            ("y Y", "copy the value under the cursor, or its path, to the clipboard"),
            ("e", "edit the value under the cursor on one line, or in $VISUAL or $EDITOR when it does not fit, then confirm the change; from the documents, the document"),
            ("E", "edit the value in $VISUAL or $EDITOR as tagged JSON"),
            ("d", "delete the field under the cursor, or from the documents, the document, once confirmed, and with R every document under it too; an element of an array is not deleted alone"),
            ("a", "add a field beside the one under the cursor, or inside the open map under it: its name, its type, then its value; not in an array"),
            ("n", "from the documents, create a document in $VISUAL or $EDITOR"),
            ("D", "from the documents, copy the document under a new ID"),
            ("r", "read the documents again with their filter"),
            ("Esc Backspace", "go back up from a subcollection"),
            ("Ctrl-G", "show the whole error of a failed filter or listing"),
            ("?", "show these keys"),
            ("Ctrl-C", "stop waiting for Firestore, else close the popup, the change or the editor, else quit"),
            ("q", "quit"),
        ],
    },
    HelpSection {
        title: "Filter editor",
        keys: &[
            ("← →  Home End", "move the cursor"),
            ("↑ ↓", "recall an earlier filter that ran, or a later one"),
            ("Backspace Delete", "delete the character before or after the cursor"),
            ("Ctrl-W Ctrl-U", "delete the word before the cursor, or everything before it"),
            ("Enter", "run the filter"),
            ("Esc", "close the editor and keep the filter before"),
            ("Ctrl-G", "show the whole error of the filter"),
        ],
    },
    HelpSection {
        title: "Value editor",
        keys: &[
            ("Enter", "show the change, to confirm it, or the error of a text that does not read as a value of the field's type"),
            ("Esc", "close the editor and change nothing"),
            ("other keys", "edit the line as in the filter editor"),
        ],
    },
    HelpSection {
        title: "New field",
        keys: &[
            ("Enter", "go on from the name to the list of types, and from the type to the value"),
            ("↑ ↓  k j", "choose the type"),
            ("Esc", "drop the field and write nothing"),
            ("other keys", "edit the name as in the filter editor"),
        ],
    },
    HelpSection {
        title: "Confirmation",
        keys: &[
            ("y", "write the change, if the document is still as it was read; else read it again and show the change over it; a new document, if none has its name"),
            ("R", "delete the document and every document under it, at any depth: in batches of 500, each after the documents under it, and the document last; only for a document with subcollections"),
            ("e", "go back to the editor with the text as it was left"),
            ("n Esc", "discard the change"),
            ("Ctrl-C", "stop waiting for the write, or stop a delete with R once its batch in flight is answered and, a second time, stop waiting for that batch, else discard the change"),
        ],
    },
    HelpSection {
        title: "Text from $VISUAL or $EDITOR that does not read",
        keys: &[
            ("e", "open the editor again on the text as it was saved"),
            ("n Esc", "discard the change"),
        ],
    },
    HelpSection {
        title: "Popup",
        keys: &[
            ("↑ ↓  k j", "scroll a line"),
            ("PgUp PgDn", "scroll a page"),
            ("Ctrl-U Ctrl-D", "scroll half a page"),
            ("g G  Home End", "go to the start or the end"),
            ("y Y", "copy the value, or its path, to the clipboard"),
            ("e E", "edit the value, as e and E do in the tree"),
            ("d", "delete the field"),
            ("a", "add a field to the map, or beside any other value"),
            ("Esc", "close the popup"),
        ],
    },
];
