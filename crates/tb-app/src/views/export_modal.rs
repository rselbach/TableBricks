use rune::{El, ScrollSpec, Tx, col, rich, row, text};
use rune_kit::syntax::{self, SyntaxTheme};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, Field, Kit, SegmentedControl, TextInput};
use tb_core::{ExportFormat, export_rows_for_engine};

use crate::icons;
use crate::state::{AppState, ExportModalState, ExportScope, OverlayState};

pub fn build_export_modal(modal: &ExportModalState, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;

    let format_switch = SegmentedControl::new(&["CSV", "JSON", "SQL INSERT"], Some(modal.format.index()))
        .label("Export format")
        .as_tabs()
        .fit()
        .scrolls(false)
        .on_pick(|s: &mut AppState, idx, _| {
            s.set_export_format(ExportFormat::from_index(idx));
        })
        .build(k)
        .key("export-format-switch");

    let preview_count = modal.rows.len().min(8);
    let preview_text = export_rows_for_engine(
        modal.engine,
        modal.format,
        modal.schema.as_deref(),
        &modal.table_name.text,
        &modal.columns,
        &modal.rows[..preview_count],
    );

    let lang = match modal.format {
        ExportFormat::Json => Some("json"),
        ExportFormat::SqlInsert => Some("sql"),
        ExportFormat::Csv => None,
    };

    let preview_child = if let Some(lang) = lang {
        let highlights = syntax::Highlighter::builtin().highlight(Some(lang), &preview_text);
        let spans = SyntaxTheme::from_kit(k).spans(&highlights, 0);
        rich(&preview_text, spans)
            .font(k.ty.mono)
            .color(c.text_base)
            .w_full()
            .wrap()
    } else {
        text(&preview_text)
            .font(k.ty.mono)
            .color(c.text_base)
            .w_full()
            .wrap()
    };

    let preview_box = k
        .scroll_bar(
            col()
                .key("export-preview-scroll")
                .w_full()
                .h(184.0)
                .min_h(0.0)
                .padding(10.0)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(preview_child),
        )
        .w_full()
        .h(184.0)
        .min_h(0.0)
        .radius(k.radius.sm)
        .fill(c.layer_01)
        .border(0.5, c.border_muted);

    let count = modal.rows.len();
    let (title, rows) = match modal.scope {
        ExportScope::Page { offset } => {
            let rows = match count {
                0 => "0 rows".to_owned(),
                1 => format!("Row {}", offset + 1),
                _ => format!("Rows {}–{}", offset + 1, offset + count as i64),
            };
            ("Export current page", rows)
        }
        ExportScope::Query { total_rows_seen } => {
            let rows = if total_rows_seen > count {
                format!("{count} of {total_rows_seen} rows")
            } else if count == 1 {
                "1 row".to_owned()
            } else {
                format!("{count} rows")
            };
            ("Export loaded rows", rows)
        }
    };
    let columns = modal.columns.len();
    let unit = if columns == 1 { "column" } else { "columns" };
    let mut summary = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(
            text(&modal.source_label)
                .font(k.ty.ui_medium)
                .color(c.text_base)
                .w_full()
                .truncate()
                .help(&modal.source_label),
        )
        .child(
            text(format!("{rows} · {columns} {unit}"))
                .font(k.ty.ui_compact)
                .color(c.text_muted)
                .wrap(),
        );
    if modal.excludes_staged_edits {
        summary = summary.child(text("Excludes staged edits").font(k.ty.ui_medium).color(c.warning.fg));
    }

    let mut body = col()
        .w_full()
        .px(20.0)
        .pb(18.0)
        .gap(12.0)
        .child(row().w_full().center_y().gap(12.0).child(summary).child(format_switch));

    if modal.format == ExportFormat::SqlInsert {
        let target_input = TextInput::new(&modal.table_name)
            .label("Target table name")
            .placeholder("students")
            .width(None)
            .on_edit(AppState::export_table_name_mut)
            .build(k)
            .key("export-table-name");
        body = body.child(Field::new().label("Target Table").control(target_input).build(k).key("export-target"));
    }

    let preview_label = if count > preview_count {
        format!("Preview (first {preview_count} rows)")
    } else {
        "Preview".to_owned()
    };
    body = body.child(
        col()
            .w_full()
            .gap(4.0)
            .child(text(preview_label).font(k.ty.small_medium).color(c.text_muted))
            .child(preview_box),
    );

    let footer = row()
        .gap(8.0)
        .child(
            Button::new("Cancel")
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Regular)
                .on_press(|s: &mut AppState| s.overlay = OverlayState::None)
                .build(k)
                .key("export-cancel-btn"),
        )
        .child(
            Button::new("Copy to Clipboard")
                .variant(ButtonVariant::Outline)
                .control_size(ControlSize::Regular)
                .icon(&icons::COPY)
                .on_press(|s: &mut AppState, tx: &mut Tx| s.copy_export_to_clipboard(tx))
                .build(k)
                .key("export-copy-btn"),
        )
        .child(
            Button::new(if modal.exporting_req.is_some() {
                "Exporting…"
            } else {
                "Save to File…"
            })
            .variant(ButtonVariant::Contrast)
            .control_size(ControlSize::Regular)
            .icon(&icons::DOWNLOAD)
            .disabled(modal.exporting_req.is_some())
            .on_press(|s: &mut AppState, tx: &mut Tx| s.save_export_to_file(tx))
            .build(k)
            .key("export-save-btn"),
        );

    Dialog::new("export-modal", title)
        .open(true)
        .width(580.0)
        .fit()
        .body_scrollable(true)
        .footer(footer)
        .on_close(|s: &mut AppState| s.overlay = OverlayState::None)
        .child(body)
        .build(k, layer);
}
