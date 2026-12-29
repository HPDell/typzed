use std::ops::Range;

use gpui_kit::{
    Action, App, ClipboardItem, Context, KeyBinding, Window,
    component::input::{Cut, EditorState, Rope, RopeExt},
};

#[derive(Clone, Copy, PartialEq, Action)]
#[action(namespace = typzed, no_json)]
pub enum EditorCommand {
    MoveUp,
    MoveDown,
    CopyUp,
    CopyDown,
    CutLine,
    CursorAbove,
    CursorBelow,
}

pub fn bind(cx: &mut App) {
    use EditorCommand::*;
    let context = Some("Input && mode == editor");
    cx.bind_keys([
        KeyBinding::new("alt-up", MoveUp, context),
        KeyBinding::new("alt-down", MoveDown, context),
        KeyBinding::new("alt-shift-up", CopyUp, context),
        KeyBinding::new("alt-shift-down", CopyDown, context),
        KeyBinding::new("ctrl-x", CutLine, context),
        KeyBinding::new("ctrl-alt-shift-up", CursorAbove, context),
        KeyBinding::new("ctrl-alt-shift-down", CursorBelow, context),
    ]);
}

type Selection = (Range<usize>, bool);

impl EditorCommand {
    pub fn apply(
        self,
        editor: &mut EditorState,
        window: &mut Window,
        cx: &mut Context<EditorState>,
    ) {
        if !editor.is_editable() || editor.is_composing() {
            return;
        }
        let mut selections = editor.selections();
        let text = editor.text();
        match self {
            Self::CursorAbove | Self::CursorBelow => {
                let step = if self == Self::CursorAbove { -1 } else { 1 };
                add_cursors(editor, &selections, step, cx);
                return;
            }
            Self::CutLine if selections.iter().any(|(range, _)| !range.is_empty()) => {
                window.dispatch_action(Box::new(Cut), cx);
                return;
            }
            _ => {}
        }

        let blocks = line_blocks(text, &selections);
        if self == Self::CutLine {
            cut_lines(editor, blocks, window, cx);
            return;
        }

        // Keep disjoint blocks in one undo step, copying only the span they affect.
        let mut replacement = String::new();
        let mut span: Option<Range<usize>> = None;
        for (rows, indices) in blocks {
            let Some((range, edited, offset)) = self.edit_block(text, &rows) else {
                continue;
            };
            let span = span.get_or_insert(range.start..range.start);
            replacement.push_str(&text.slice(span.end..range.start).to_string());
            let destination = span.start + replacement.len() + offset;
            replacement.push_str(&edited);
            span.end = range.end;
            let source = text.line_start_offset(rows.start);
            for index in indices {
                let range = &mut selections[index].0;
                range.start = destination + (range.start - source);
                range.end = destination + (range.end - source);
            }
        }
        if let Some(range) = span {
            replace_range(editor, range, replacement, window, cx);
            editor.set_selections(selections, cx);
        }
    }

    // The offset is the start of the moved or duplicated lines within the replacement.
    fn edit_block(self, text: &Rope, rows: &Range<usize>) -> Option<(Range<usize>, String, usize)> {
        let start = text.line_start_offset(rows.start);
        let end = line_end(text, rows.end - 1);
        let content = text.slice(start..end);
        match self {
            Self::MoveUp if rows.start > 0 => {
                let previous = text.line_start_offset(rows.start - 1);
                let boundary = line_end(text, rows.start - 1);
                let separator = text.slice(boundary..start);
                let neighbor = text.slice(previous..boundary);
                Some((previous..end, format!("{content}{separator}{neighbor}"), 0))
            }
            Self::MoveDown if rows.end < text.lines_len() => {
                let next = text.line_start_offset(rows.end);
                let stop = line_end(text, rows.end);
                let separator = text.slice(end..next);
                let neighbor = text.slice(next..stop);
                Some((
                    start..stop,
                    format!("{neighbor}{separator}{content}"),
                    stop - end,
                ))
            }
            Self::CopyUp | Self::CopyDown => {
                let separator = newline(text, rows.end - 1);
                if self == Self::CopyUp {
                    Some((start..start, format!("{content}{separator}"), 0))
                } else {
                    Some((end..end, format!("{separator}{content}"), separator.len()))
                }
            }
            _ => None,
        }
    }
}

fn replace_range(
    editor: &mut EditorState,
    range: Range<usize>,
    new_text: String,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    // An explicit edit range lets GPUI record the original cursors for undo.
    let text = editor.text();
    let range = lsp_types::Range::new(
        text.offset_to_position(range.start),
        text.offset_to_position(range.end),
    );
    editor.apply_lsp_edits(&vec![lsp_types::TextEdit::new(range, new_text)], window, cx);
}

fn add_cursors(
    editor: &mut EditorState,
    selections: &[Selection],
    step: i32,
    cx: &mut Context<EditorState>,
) {
    // Use buffer lines, independent of wrapping and the width of individual glyphs.
    let text = editor.text();
    let mut positions: Vec<_> = selections
        .iter()
        .map(|(range, reversed)| {
            text.offset_to_position(if *reversed { range.start } else { range.end })
        })
        .collect();
    positions.sort_by_key(|position| position.line);
    if step < 0 {
        positions.reverse();
    }
    // A cursor clamped to the end of a short line inherits the column of the
    // preceding cursor in the same vertical run when the shortcut is repeated.
    let mut targets = Vec::new();
    let mut previous = None;
    for mut position in positions {
        let Some(row) = position.line.checked_add_signed(step) else {
            continue;
        };
        if row as usize >= text.lines_len() {
            continue;
        }
        if let Some((offset, column)) = previous
            && offset == text.position_to_offset(&position)
        {
            position.character = column;
        }
        position.line = row;
        let offset = text
            .position_to_offset(&position)
            .min(line_end(text, row as usize));
        previous = Some((offset, position.character));
        targets.push(offset);
    }
    for offset in targets {
        editor.add_selection(offset..offset, cx);
    }
}

fn cut_lines(
    editor: &mut EditorState,
    blocks: Vec<(Range<usize>, Vec<usize>)>,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    let text = editor.text();
    let mut clipboard = String::new();
    let mut ranges = Vec::new();
    for (rows, _) in blocks {
        let start = text.line_start_offset(rows.start);
        let end = text.line_start_offset(rows.end);
        clipboard.push_str(&text.slice(start..end).to_string());
        // The last line has no terminator. Include the preceding break in the deletion.
        let delete_start = if rows.end == text.lines_len() {
            clipboard.push_str(newline(text, rows.start));
            if rows.start == 0 {
                0
            } else {
                line_end(text, rows.start - 1)
            }
        } else {
            start
        };
        ranges.push((delete_start..end, false));
    }
    cx.write_to_clipboard(ClipboardItem::new_string(clipboard));
    if ranges.len() == 1 {
        replace_range(editor, ranges.remove(0).0, String::new(), window, cx);
    } else {
        editor.set_selections(ranges, cx);
        editor.replace("", window, cx);
    }
}

// Coalesce adjacent lines and keep the original selection order, including the active cursor.
fn line_blocks(text: &Rope, selections: &[Selection]) -> Vec<(Range<usize>, Vec<usize>)> {
    let mut order: Vec<_> = (0..selections.len()).collect();
    order.sort_by_key(|&index| selections[index].0.start);
    let mut blocks: Vec<(Range<usize>, Vec<usize>)> = Vec::new();
    for index in order {
        let range = &selections[index].0;
        let start = text.offset_to_point(range.start).row;
        let end = text
            .offset_to_point(range.end.saturating_sub(1).max(range.start))
            .row
            + 1;
        if let Some((rows, indices)) = blocks.last_mut()
            && start <= rows.end
        {
            rows.end = rows.end.max(end);
            indices.push(index);
        } else {
            blocks.push((start..end, vec![index]));
        }
    }
    blocks
}

fn line_end(text: &Rope, row: usize) -> usize {
    let end = text.line_end_offset(row);
    if text.char_at(end) == Some('\n') && end > 0 && text.char_at(end - 1) == Some('\r') {
        end - 1
    } else {
        end
    }
}

fn newline(text: &Rope, row: usize) -> &'static str {
    let row = row.min(text.lines_len().saturating_sub(2));
    if text.line_end_offset(row) != line_end(text, row) {
        "\r\n"
    } else {
        "\n"
    }
}
