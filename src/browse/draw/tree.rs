use super::{document_id, wait_label, Viewport, BROWSE_SCROLL_PADDING, SELECTION_MARKER};
use crate::browse::state::{Browser, Load, Pane};
use crate::browse::tree::{Fold, Listing, Row, Tree};
use crate::render::{counted, cut_middle, type_name, View};
use firestore::gcloud_sdk::google::firestore::v1::value::ValueType;
use firestore::gcloud_sdk::google::firestore::v1::Value;
use firestore::FirestoreDocument;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, HighlightSpacing, Paragraph, Row as TableRow, Table, Wrap};
use ratatui::Frame;
use std::time::Duration;

/// The width of the type column of the tree, which holds the longest type name.
const TREE_TYPE_WIDTH: usize = 10;

const TREE_COLUMN_GAP: usize = 2;

/// The narrowest tree pane that keeps its type column, so that a narrow one keeps its room for
/// the values.
const TREE_PANE_MIN_WIDTH_WITH_TYPES: u16 = 50;

/// What the title of the tree of a document says after its ID, while the document is new since
/// the documents were read, the second where the first does not fit beside the whole ID.
const NEW_DOCUMENT_TITLE_NOTES: [&str; 2] = [" · new, may not match the filter", " · new"];

impl Browser {
    pub(super) fn draw_tree(
        &self,
        frame: &mut Frame,
        area: Rect,
        viewport: &mut Viewport,
        listing_waited: Option<Duration>,
    ) {
        let level = self.level();
        let Some(document) = level.selected_document() else {
            let block = self.pane_block(Pane::Tree, Line::default());
            let note = self.nothing_to_show().unwrap_or_default();
            frame.render_widget(
                Paragraph::new(note)
                    .dim()
                    .wrap(Wrap { trim: true })
                    .block(block),
                area,
            );
            return;
        };
        let tree = level.tree();
        let rows = tree.rows(document);
        let cursor = tree.cursor();
        let title_width = usize::from(area.width).saturating_sub(4);
        let beside_id = title_width.saturating_sub(Span::from(document_id(document)).width());
        let note = if level.is_new(document) {
            NEW_DOCUMENT_TITLE_NOTES
                .into_iter()
                .find(|note| Span::from(*note).width() <= beside_id)
                .unwrap_or_default()
        } else {
            ""
        };
        let id_width = title_width.saturating_sub(Span::from(note).width());
        let title = Line::from(vec![
            Span::from(format!(" {}", cut_middle(document_id(document), id_width))),
            Span::from(note).yellow(),
            Span::from(" "),
        ]);
        let mut block = self.pane_block(Pane::Tree, title);
        if let Some(row) = rows.get(cursor) {
            let path = self.row_path(row, document);
            block = block.title_bottom(format!(" {} ", cut_middle(&path, title_width)));
        }
        let inner = block.inner(area);
        if self.focus() == Pane::Tree {
            viewport.page_rows = usize::from(inner.height);
        }
        let view = self.value_view();
        let columns = TreeColumns::new(document, area.width);
        let gap = rows
            .iter()
            .position(|row| matches!(row, Row::Subcollections(_)));
        let offset = scrolled(
            viewport.tree.offset(),
            cursor,
            rows.len(),
            usize::from(inner.height),
            gap,
        );
        let table_rows: Vec<TableRow> = rows
            .iter()
            .map(|row| columns.row(row, tree.listing(), &view, listing_waited))
            .collect();
        viewport.tree.select(Some(cursor));
        *viewport.tree.offset_mut() = offset;
        frame.render_stateful_widget(
            Table::new(table_rows, columns.widths())
                .column_spacing(u16::try_from(TREE_COLUMN_GAP).unwrap_or(u16::MAX))
                .block(block)
                .row_highlight_style(self.cursor_style(Pane::Tree))
                .highlight_symbol(SELECTION_MARKER)
                .highlight_spacing(HighlightSpacing::Always),
            area,
            &mut viewport.tree,
        );
    }

    /// Why no document is selected, and what to do about it. `None` while the first documents
    /// are still loading, which the documents pane shows.
    fn nothing_to_show(&self) -> Option<String> {
        let level = self.level();
        let note = match (level.documents(), level.load()) {
            (Some(_), _) if level.filter().is_empty() => format!(
                "no documents in {} (a mistyped path looks the same)",
                level.path()
            ),
            (Some(_), _) => "no documents match · / edits the filter".to_string(),
            (None, Load::Stopped { .. }) => {
                "stopped before the first answer · / edits the filter".to_string()
            }
            (None, Load::Failed { .. }) => {
                "the query failed · / edits the filter · r reads again".to_string()
            }
            (None, Load::Done | Load::Pending { .. }) => return None,
        };
        Some(note)
    }
}

/// The first of `len` rows to draw in `height` lines, from `offset` in the frame before. It
/// keeps [`BROWSE_SCROLL_PADDING`] rows on either side of the cursor where there are rows, and
/// moves from `offset` only as far as that needs, or as far back as fills the lines. The row at
/// `gap` takes a blank line above it.
fn scrolled(offset: usize, cursor: usize, len: usize, height: usize, gap: Option<usize>) -> usize {
    let Some(last) = len.checked_sub(1) else {
        return 0;
    };
    let lines = |first: usize, end: usize| {
        end + 1 - first + usize::from(gap.is_some_and(|gap| first <= gap && gap <= end))
    };
    let padding = BROWSE_SCROLL_PADDING.min(height.saturating_sub(1) / 2);
    let below = cursor.saturating_add(padding).min(last);
    let mut first = offset.min(cursor.saturating_sub(padding));
    while first < cursor && lines(first, below) > height {
        first += 1;
    }
    while first > 0 && lines(first - 1, last) <= height {
        first -= 1;
    }
    first
}

/// The widths of the columns of the tree: the names, the types and the values, after the
/// selection marker and [`TREE_COLUMN_GAP`] apart.
struct TreeColumns {
    name: usize,
    types: bool,
    value: usize,
    /// The whole row, which the rows of subcollections take.
    row: usize,
}

impl TreeColumns {
    /// The columns of the tree of `document` in a pane `pane_width` wide. The name column fits
    /// the widest field name the document has at any depth, whatever is expanded, so that the
    /// values stay put while rows expand and from one document to another of the same shape. It
    /// takes at most a third of the pane.
    fn new(document: &FirestoreDocument, pane_width: u16) -> Self {
        let room = usize::from(pane_width).saturating_sub(2 + Span::from(SELECTION_MARKER).width());
        let widest = Tree::widest_field(document, RowName::indent_width);
        let name = widest.min(room / 3);
        let types = pane_width >= TREE_PANE_MIN_WIDTH_WITH_TYPES;
        let taken = name
            + TREE_COLUMN_GAP
            + if types {
                TREE_TYPE_WIDTH + TREE_COLUMN_GAP
            } else {
                0
            };
        Self {
            name,
            types,
            value: room.saturating_sub(taken),
            row: room,
        }
    }

    fn widths(&self) -> Vec<Constraint> {
        let length =
            |columns: usize| Constraint::Length(u16::try_from(columns).unwrap_or(u16::MAX));
        let mut widths = vec![length(self.name)];
        if self.types {
            widths.push(length(TREE_TYPE_WIDTH));
        }
        widths.push(Constraint::Fill(1));
        widths
    }

    fn column_count(&self) -> u16 {
        if self.types {
            3
        } else {
            2
        }
    }

    /// The cells of `row`, each cut to its column with a `…`. The subcollections and their group
    /// take the whole row, apart from the columns of the fields. `listing_waited` is how long the
    /// subcollections have been listed for, while they are.
    fn row(
        &self,
        row: &Row<'_>,
        listing: &Listing,
        view: &View<'_>,
        listing_waited: Option<Duration>,
    ) -> TableRow<'static> {
        let (kind, value, value_style) = match row {
            // What an expanded map or array holds shows on the rows under it.
            Row::Field {
                value,
                fold: Fold::Expanded,
                ..
            } => (type_name(value), String::new(), Style::new()),
            // The value says null, and the type would say it again.
            Row::Field { value, .. }
                if matches!(value.value_type, None | Some(ValueType::NullValue(_))) =>
            {
                ("", view.leaf_value(value), value_style(value))
            }
            Row::Field { value, .. } => {
                (type_name(value), view.leaf_value(value), value_style(value))
            }
            Row::Subcollections(_) => return self.group_row(row, listing, listing_waited),
            Row::Subcollection(_) => {
                let name = RowName::of(row).cut(self.row);
                return TableRow::new([Cell::from(name).column_span(self.column_count())]);
            }
        };
        let name = RowName::of(row).cut(self.name);
        let value = console::truncate_str(&value, self.value, "…").into_owned();
        let mut cells = vec![Cell::from(name)];
        if self.types {
            cells.push(Cell::from(kind).dim());
        }
        cells.push(Cell::from(value).style(value_style));
        TableRow::new(cells)
    }

    /// The row of the group of subcollections: its name in italics and what its listing is
    /// doing, a line apart from the fields, one of which can be named `subcollections` too.
    fn group_row(
        &self,
        row: &Row<'_>,
        listing: &Listing,
        listing_waited: Option<Duration>,
    ) -> TableRow<'static> {
        let state = match (listing, listing_waited) {
            (Listing::Pending(_), Some(waited)) => Some(wait_label("listing", waited)),
            (Listing::NotListed | Listing::Pending(_), _) => None,
            (Listing::Listed(collection_ids), _) => {
                let count = counted(collection_ids.len(), "collection", "collections");
                Some(Span::from(count).dim())
            }
            (Listing::Failed(_), _) => Some(Span::from("failed").red()),
        };
        let name = RowName::of(row);
        let state_width = state
            .as_ref()
            .map_or(0, |state| TREE_COLUMN_GAP + state.width());
        let name = name.cut(self.row.saturating_sub(state_width));
        let mut spans = vec![Span::from(name).italic()];
        if let Some(state) = state {
            spans.push(Span::from(" ".repeat(TREE_COLUMN_GAP)));
            spans.push(state);
        }
        TableRow::new([Cell::from(Line::from(spans)).column_span(self.column_count())])
            .top_margin(1)
    }
}

/// The name of a row as the tree shows it: two columns of indent a level, the fold marker and a
/// space, then the field name, the position in the array or the collection ID.
struct RowName {
    depth: usize,
    fold: Fold,
    label: String,
}

impl RowName {
    fn of(row: &Row<'_>) -> Self {
        match row {
            Row::Field { path, fold, .. } => Self {
                depth: path.depth(),
                fold: *fold,
                label: path.last().map(ToString::to_string).unwrap_or_default(),
            },
            Row::Subcollections(fold) => Self {
                depth: row.depth(),
                fold: *fold,
                label: "subcollections".to_string(),
            },
            Row::Subcollection(collection_id) => Self {
                depth: row.depth(),
                fold: Fold::Collapsed,
                label: collection_id.to_string(),
            },
        }
    }

    /// The columns before the label of a name `depth` levels down.
    fn indent_width(depth: usize) -> usize {
        2 * depth + 2
    }

    /// This name in at most `width` columns, the label cut in the middle when it does not fit,
    /// and the indent too when the label would keep less than two columns.
    fn cut(&self, width: usize) -> String {
        let indent = format!("{}{} ", "  ".repeat(self.depth), self.fold.marker());
        match width.saturating_sub(Self::indent_width(self.depth)) {
            room if room >= 2 => format!("{indent}{}", cut_middle(&self.label, room)),
            _ => cut_middle(&format!("{indent}{}", self.label), width),
        }
    }
}

impl Fold {
    fn marker(self) -> char {
        match self {
            Self::Leaf => ' ',
            Self::Collapsed => '▸',
            Self::Expanded => '▾',
        }
    }
}

/// The colour of a value, as [`Theme::new`](crate::render::Theme::new) gives it in a table.
fn value_style(value: &Value) -> Style {
    match &value.value_type {
        None | Some(ValueType::NullValue(_)) => Style::new().dim().italic(),
        Some(ValueType::BooleanValue(_)) => Style::new().yellow(),
        Some(
            ValueType::IntegerValue(_) | ValueType::DoubleValue(_) | ValueType::GeoPointValue(_),
        ) => Style::new().cyan(),
        Some(ValueType::StringValue(_)) => Style::new().green(),
        Some(ValueType::TimestampValue(_)) => Style::new().magenta(),
        Some(ValueType::ReferenceValue(_)) => Style::new().blue().underlined(),
        Some(_) => Style::new().dim(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browse::draw::tests::{column_of, in_tree_at, line_with, row_of, TestScreen};
    use crate::browse::fixtures::{browser_of, save, stored, READ_AT};
    use crate::browse::state::{Effect, Message};
    use crate::browse::write::WriteOutcome;
    use crate::render::fixtures::{document, dune, string};
    use crossterm::event::KeyCode;
    use ratatui::style::{Color, Modifier};

    #[test]
    fn a_string_longer_than_a_table_cell_shows_whole_in_a_wide_pane() {
        let note = format!("start-{}-end", "x".repeat(90));
        let browser = browser_of(
            "books",
            "",
            vec![document("noted", vec![("note", string(&note))])],
        );

        let lines = TestScreen::new(200, 12).draw(&browser);

        assert!(lines.iter().any(|line| line.contains(&note)));
    }

    #[test]
    fn an_empty_result_says_what_to_do() {
        let filtered = browser_of("books", "WHERE pages > 10000", Vec::new());
        let lines = TestScreen::new(80, 24).draw(&filtered);
        assert!(line_with(&lines, "no documents match").contains("/ edits the filter"));

        let unfiltered = browser_of("books", "", Vec::new());
        let lines = TestScreen::new(80, 24).draw(&unfiltered);
        line_with(&lines, "no documents in books");
        assert!(!lines.iter().any(|line| line.contains("no documents match")));
    }

    #[test]
    fn the_bottom_border_of_the_tree_shows_the_path_of_the_cursor() {
        let mut browser = in_tree_at(vec![dune()], "tags");
        let mut screen = TestScreen::new(80, 24);
        screen.press(&mut browser, KeyCode::Right);

        let lines = screen.press(&mut browser, KeyCode::Down);

        assert!(line_with(&lines, "└ tags[0] ─").ends_with("┘"));
        let at_location = in_tree_at(vec![dune()], "location");
        line_with(&screen.draw(&at_location), "└ `location` ─");
    }

    #[test]
    fn the_cursor_is_one_bar_without_the_colours_and_dim_of_its_cells() {
        for field in ["author", "subtitle"] {
            let browser = in_tree_at(vec![dune()], field);
            let mut screen = TestScreen::new(80, 24);
            let lines = screen.draw(&browser);

            let y = row_of(&lines[2..], &format!(" {field} ")) + 2;
            let tree_x = u16::try_from(column_of(&lines, "┌ dune", "┌ dune")).expect("a column");
            for x in tree_x + 2..79 {
                let cell = screen.cell(x, y);
                assert_eq!(cell.fg, Color::Reset, "{field} at {x}");
                assert!(cell.modifier.contains(Modifier::REVERSED), "{field} at {x}");
                assert!(
                    !cell
                        .modifier
                        .intersects(Modifier::DIM | Modifier::ITALIC | Modifier::UNDERLINED),
                    "{field} at {x}"
                );
            }
        }
    }

    #[test]
    fn the_values_stay_put_while_rows_expand_and_between_documents_of_one_shape() {
        let mut sequel = dune();
        sequel.name = sequel.name.replace("dune", "dune-messiah");
        sequel
            .fields
            .insert("title".to_string(), string("Dune Messiah"));
        let mut browser = in_tree_at(vec![dune(), sequel], "address");
        let mut screen = TestScreen::new(80, 24);

        let collapsed = screen.draw(&browser);
        let expanded = screen.press(&mut browser, KeyCode::Right);
        browser.update(Message::SwitchPane);
        let other = screen.press(&mut browser, KeyCode::Down);

        let value_column = column_of(&collapsed, " title ", "Dune");
        assert_eq!(column_of(&expanded, " title ", "Dune"), value_column);
        assert_eq!(column_of(&expanded, " city ", "London"), value_column);
        assert_eq!(column_of(&other, " title ", "Dune Messiah"), value_column);
    }

    #[test]
    fn the_cursor_keeps_two_rows_in_view_below_it() {
        let fields: Vec<(String, Value)> = (0..40)
            .map(|number| (format!("field_{number:02}"), string("value")))
            .collect();
        let many = document(
            "many",
            fields
                .iter()
                .map(|(name, field)| (name.as_str(), field.clone()))
                .collect(),
        );
        let mut browser = in_tree_at(vec![many], "field_00");
        let mut screen = TestScreen::new(80, 12);

        for _ in 0..12 {
            screen.press(&mut browser, KeyCode::Down);
        }
        let lines = screen.draw(&browser);

        let bottom = lines
            .iter()
            .rposition(|line| line.starts_with('│') && line.contains("field_"))
            .expect("a field row");
        assert!(lines[bottom].contains("field_14"), "{}", lines.join("\n"));
    }

    #[test]
    fn a_new_document_once_written_is_marked_in_the_title_of_its_tree_until_read_again() {
        let mut browser = browser_of("books", "", vec![stored(dune(), READ_AT)]);
        let mut screen = TestScreen::new(80, 24);
        screen.press(&mut browser, KeyCode::Char('n'));
        save(
            &mut browser,
            r#"{"__name__": "books/dune-2", "title": "Dune"}"#,
        );
        assert!(matches!(
            browser.update(Message::Confirm),
            Some(Effect::Write(_))
        ));
        let created = stored(document("dune-2", vec![("title", string("Dune"))]), READ_AT);
        browser.update(Message::Written {
            outcome: Ok(WriteOutcome::Written(created.clone())),
        });

        let written = screen.draw(&browser);
        assert!(matches!(
            browser.update(Message::Reload),
            Some(Effect::Query(_))
        ));
        browser.update(Message::DocumentsLoaded {
            outcome: Ok(vec![stored(dune(), READ_AT), created]),
        });
        let read_again = screen.draw(&browser);

        line_with(&written, "┌ dune-2 · new, may not match the filter ");
        line_with(&read_again, "┌ dune-2 ");
        assert!(!read_again.iter().any(|line| line.contains("may not match")));
    }
}
