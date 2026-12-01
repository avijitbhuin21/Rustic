//! `pdf_inspect` and `pdf_edit` — agent access to the Palimpsest PDF engine.
//!
//! Both run in the out-of-process worker of `tools::pdf_edit`. `pdf_edit`
//! replays its edits on a snapshot of the file *outside* the per-file lock
//! (parsing a large PDF can take seconds), then writes through
//! `guarded_write` only if the source is still byte-identical to that
//! snapshot. Ids are reproducible for the same bytes, so the ids returned
//! after a save are re-read from the saved file.

use std::collections::BTreeSet;

use anyhow::Result;
use serde_json::{json, Value};

use crate::provider::ToolDef;
use crate::task::permissions::PermissionLevel;
use crate::task::PermissionOp;
use crate::tools::file_ops::{check_sensitive_path, check_write_scope, resolve_with_scope};
use crate::tools::guarded_write::{guarded_write, GuardedAbort, Prepared, WriteTool};
use crate::tools::pdf_edit::{self, PdfEditOp, PdfEditRequest};
use crate::tools::{coerce_batch_array, coerce_bool, ToolContext, ToolOutput};

/// Pages shown by `pdf_inspect` when `pages` is omitted.
const DEFAULT_PAGES: u32 = 10;
/// Most pages one `pdf_inspect` call may list.
const MAX_PAGES: usize = 20;

pub fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "pdf_inspect".into(),
            description: "Read the editable structure of a PDF: text blocks (paragraphs, \
                          headings, table cells) and their lines with ids, font, size, colour \
                          and position, plus images. Use the ids with `pdf_edit`. Coordinates \
                          are PDF points, origin bottom-left, y up. Pair with \
                          `read_file(path, pages: \"N\")` to SEE the page."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to a .pdf file" },
                    "pages": {
                        "type": "string",
                        "description": "1-based pages, e.g. \"2\", \"1-3\", \"1,4-5\" \
                                        (max 20). Default: the first 10."
                    },
                    "include_paths": {
                        "type": "boolean",
                        "description": "Also list vector paths (rules, boxes, shapes). \
                                        Default false: only their count is shown."
                    }
                },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "pdf_edit".into(),
            description: "Edit a PDF in place with the Palimpsest engine: only the touched \
                          content is rewritten; fonts, layout and everything else stay as they \
                          are. Get ids from `pdf_inspect` first (ids from an older inspect may \
                          be stale after a save). All `edits` apply in order and are saved \
                          together; if any edit fails nothing is written. The result lists \
                          per-edit notes and the fresh structure of the touched pages; check \
                          the result visually with `read_file(path, pages)`.\n\
                          Ops:\n\
                          • `replace_block` {page,id,text} — rewrite a paragraph/cell; re-wraps \
                            inside the block width. id = block id. `\\n` = hard break.\n\
                          • `replace_line` {page,id,text} — rewrite one line, no wrapping. \
                            id = line id.\n\
                            Both accept `overflow`: `grow` (default, adds lines below), \
                            `shrink` (condense to fit, up to 80%), `report` (fail instead).\n\
                          • `delete` {page,id} — remove a text run, image or path.\n\
                          • `move` {page,id,dx,dy} — shift an object by points.\n\
                          • `fit` {page,id,rect:[x0,y0,x1,y1]} — place an object into a box.\n\
                          • `resize` {page,id,w,h,anchor?,keep_aspect?,mode?} — anchor one of \
                            top_left/top/top_right/left/center/right/bottom_left/bottom/\
                            bottom_right; mode `scale` (default) or `reflow`.\n\
                          • `replace_image` {page,id,image} — swap an image's pixels for an \
                            image file (path); placement is kept.\n\
                          • `duplicate` {page,ids:[…],dx,dy,target_page?} — copy objects \
                            (pass ALL run ids of a line, from `pdf_inspect`'s line `runs`) and \
                            paint the copies moved by dx/dy, optionally onto another page. Copies \
                            look identical and take the page's next ids; then edit them with \
                            `replace_line`/`move` (e.g. copy a table row, then retype it).\n\
                          Limits: cannot add brand-new text objects or pages (duplicate an \
                          existing one instead); scripts that need \
                          shaping (Hindi, Arabic…) are refused; pages whose text is outlined \
                          or scanned have no editable text."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the source .pdf" },
                    "edits": {
                        "type": "array",
                        "description": "Edits applied in order. Each has `op`, `page` \
                                        (1-based) and `id`, plus the op's fields.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {
                                    "type": "string",
                                    "enum": ["replace_block", "replace_line", "delete", "move",
                                             "fit", "resize", "replace_image", "duplicate"]
                                },
                                "page": { "type": "integer" },
                                "id": { "type": "integer" },
                                "ids": { "type": "array", "items": { "type": "integer" },
                                         "description": "duplicate: object ids to copy" },
                                "target_page": { "type": "integer" },
                                "text": { "type": "string" },
                                "overflow": { "type": "string", "enum": ["grow", "shrink", "report"] },
                                "dx": { "type": "number" },
                                "dy": { "type": "number" },
                                "rect": { "type": "array", "items": { "type": "number" } },
                                "w": { "type": "number" },
                                "h": { "type": "number" },
                                "anchor": { "type": "string" },
                                "keep_aspect": { "type": "boolean" },
                                "mode": { "type": "string", "enum": ["scale", "reflow"] },
                                "image": { "type": "string", "description": "Image file path" }
                            },
                            "required": ["op", "page"]
                        }
                    },
                    "save_as": {
                        "type": "string",
                        "description": "Write the result to this new .pdf instead of \
                                        overwriting `path` (e.g. to fill a template)."
                    },
                    "overwrite": {
                        "type": "boolean",
                        "description": "Allow `save_as` to replace an existing file."
                    }
                },
                "required": ["path", "edits"]
            }),
        },
    ]
}

/// Dispatch for both PDF tools.
pub async fn execute(name: &str, params: Value, context: &ToolContext) -> Result<ToolOutput> {
    match name {
        "pdf_inspect" => inspect(params, context).await,
        _ => edit(params, context).await,
    }
}

/// Resolves a PDF path for reading, returning the absolute path or an error output.
async fn resolve_pdf(
    context: &ToolContext,
    path: &str,
) -> std::result::Result<std::path::PathBuf, ToolOutput> {
    if path.is_empty() {
        return Err(ToolOutput::text("path is required", true));
    }
    if !path.to_ascii_lowercase().ends_with(".pdf") {
        return Err(ToolOutput::text(
            format!("NOT_A_PDF: '{path}' does not end in .pdf."),
            true,
        ));
    }
    let full = resolve_with_scope(context, path)?;
    if let Some(blocked) = check_sensitive_path(path, &full, context).await {
        return Err(blocked);
    }
    Ok(full)
}

/// Runs the worker off the async runtime.
async fn run_worker(
    request: PdfEditRequest,
) -> std::result::Result<pdf_edit::PdfEditOutcome, String> {
    tokio::task::spawn_blocking(move || pdf_edit::edit(&request))
        .await
        .map_err(|e| format!("the PDF worker task failed: {e}"))?
}

/// Parses a page spec like `"1,3-5"` into sorted unique pages.
fn parse_pages(spec: &str) -> std::result::Result<Vec<u32>, String> {
    let mut out = BTreeSet::new();
    for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let bad = || format!("invalid pages \"{spec}\" (use e.g. \"2\", \"1-3\", \"1,4-5\")");
        let (a, b) = match part.split_once('-') {
            Some((a, b)) => (a.trim(), b.trim()),
            None => (part, part),
        };
        let a: u32 = a.parse().map_err(|_| bad())?;
        let b: u32 = b.parse().map_err(|_| bad())?;
        if a == 0 || b < a {
            return Err(bad());
        }
        for p in a..=b {
            out.insert(p);
            if out.len() > MAX_PAGES {
                return Err(format!("at most {MAX_PAGES} pages per call"));
            }
        }
    }
    if out.is_empty() {
        return Err(format!("invalid pages \"{spec}\""));
    }
    Ok(out.into_iter().collect())
}

/// Inspects `pages` of the file at `abs` and renders the compact view.
async fn inspect_pages(
    abs: &std::path::Path,
    display: &str,
    pages: &[u32],
    include_paths: bool,
) -> std::result::Result<String, String> {
    let request = PdfEditRequest {
        path: abs.to_string_lossy().into_owned(),
        ops: Vec::new(),
        page: pages[0],
        want_pdf: false,
        pages: pages[1..].to_vec(),
    };
    let outcome = run_worker(request).await?;
    let state: Value = serde_json::from_str(&outcome.state).map_err(|e| e.to_string())?;
    Ok(render_state(&state, display, include_paths))
}

async fn inspect(params: Value, context: &ToolContext) -> Result<ToolOutput> {
    let path = params["path"].as_str().unwrap_or("");
    let full = match resolve_pdf(context, path).await {
        Ok(p) => p,
        Err(out) => return Ok(out),
    };
    let pages = match params["pages"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(spec) => match parse_pages(spec) {
            Ok(p) => p,
            Err(e) => return Ok(ToolOutput::text(e, true)),
        },
        None => (1..=DEFAULT_PAGES).collect(),
    };
    let include_paths = coerce_bool(&params["include_paths"]);
    Ok(
        match inspect_pages(&full, path, &pages, include_paths).await {
            Ok(view) => ToolOutput::text(view, false),
            Err(e) => ToolOutput::text(format!("PDF_ERROR: {e}"), true),
        },
    )
}

/// Hex colour from the engine's `[r,g,b]` in `0..=1`.
fn hex_color(v: &Value) -> Option<String> {
    let c = v.as_array()?;
    let ch = |i: usize| -> Option<u8> {
        Some((c.get(i)?.as_f64()?.clamp(0.0, 1.0) * 255.0).round() as u8)
    };
    let (r, g, b) = (ch(0)?, ch(1)?, ch(2)?);
    Some(format!("#{r:02x}{g:02x}{b:02x}"))
}

/// `[x0,y0,x1,y1]` with whole points.
fn rect(v: &Value) -> String {
    let n: Vec<String> = v
        .as_array()
        .map(|a| {
            a.iter()
                .map(|x| format!("{:.0}", x.as_f64().unwrap_or(0.0)))
                .collect()
        })
        .unwrap_or_default();
    format!("[{}]", n.join(","))
}

/// Font description of a text run object.
fn run_style(obj: &Value) -> String {
    let mut s = format!(
        "{} {}pt",
        obj["font"]
            .as_str()
            .filter(|f| !f.is_empty())
            .unwrap_or("?"),
        (obj["size"].as_f64().unwrap_or(0.0) * 10.0).round() / 10.0
    );
    if obj["bold"].as_bool() == Some(true) {
        s.push_str(" bold");
    }
    if obj["italic"].as_bool() == Some(true) {
        s.push_str(" italic");
    }
    if let Some(c) = hex_color(&obj["color"]) {
        s.push(' ');
        s.push_str(&c);
    }
    if obj["in_form"].as_bool() == Some(true) {
        s.push_str(" (in shared form: edits affect every use)");
    }
    s
}

/// Renders one page's objects and layout for the model.
fn render_page(objects: &Value, layout: &Value, include_paths: bool) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let by_id: std::collections::HashMap<u64, &Value> = objects["objects"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|o| Some((o["id"].as_u64()?, o)))
                .collect()
        })
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "## Page {} — {}x{} pt, text: {}{}",
        objects["page"],
        objects["width"],
        objects["height"],
        objects["text"].as_str().unwrap_or("?"),
        if objects["text_editable"].as_bool() == Some(true) {
            " (editable)"
        } else {
            " (NOT editable)"
        }
    );
    for w in objects["warnings"].as_array().into_iter().flatten() {
        let _ = writeln!(out, "warning: {}", w.as_str().unwrap_or(""));
    }
    if objects["truncated"].as_bool() == Some(true) {
        let _ = writeln!(out, "warning: page too complex, objects list is incomplete");
    }
    let blocks = layout["blocks"].as_array().cloned().unwrap_or_default();
    if !blocks.is_empty() {
        let _ = writeln!(
            out,
            "Text blocks (block id → replace_block, line id → replace_line, runs → duplicate ids):"
        );
    }
    for b in &blocks {
        let lines = b["lines"].as_array().cloned().unwrap_or_default();
        let style = lines
            .first()
            .and_then(|l| l["runs"].as_array()?.first()?.as_u64())
            .and_then(|r| by_id.get(&r))
            .map(|o| run_style(o))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "- block {} {} {} {}: {}",
            b["id"],
            rect(&b["bbox"]),
            b["align"].as_str().unwrap_or(""),
            style,
            b["text"]
        );
        for l in &lines {
            let runs: Vec<String> = l["runs"]
                .as_array()
                .map(|a| a.iter().map(|v| v.to_string()).collect())
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "    line {} {} runs [{}]: {}",
                l["id"],
                rect(&l["bbox"]),
                runs.join(","),
                l["text"]
            );
        }
    }
    let mut paths = 0usize;
    for o in objects["objects"].as_array().into_iter().flatten() {
        match o["kind"].as_str() {
            Some("image") => {
                let _ = writeln!(
                    out,
                    "- image {} {} {}x{} px{}",
                    o["id"],
                    rect(&o["bbox"]),
                    o["pixel_width"],
                    o["pixel_height"],
                    if o["in_form"].as_bool() == Some(true) {
                        " (in shared form)"
                    } else {
                        ""
                    }
                );
            }
            Some("path") => {
                paths += 1;
                if include_paths {
                    let kind = match (o["fill"].as_bool(), o["stroke"].as_bool()) {
                        (Some(true), Some(true)) => "fill+stroke",
                        (Some(true), _) => "fill",
                        _ => "stroke",
                    };
                    let _ = writeln!(out, "- path {} {} {kind}", o["id"], rect(&o["bbox"]));
                }
            }
            _ => {}
        }
    }
    if paths > 0 && !include_paths {
        let _ = writeln!(out, "Vector paths: {paths} (include_paths=true to list)");
    }
    out
}

/// Renders a worker state (main page plus `pages`) for the model.
fn render_state(state: &Value, display: &str, include_paths: bool) -> String {
    let info = &state["info"];
    let mut out = format!(
        "PDF '{display}' — {} page(s), PDF {}{}{}{}. Coordinates: points, origin bottom-left, y up.\n\n",
        info["pages"],
        info["version"].as_str().unwrap_or("?"),
        if info["signed"].as_bool() == Some(true) { ", DIGITALLY SIGNED (any edit invalidates the signature)" } else { "" },
        if info["was_encrypted"].as_bool() == Some(true) { ", encrypted (saved without encryption)" } else { "" },
        if info["tagged"].as_bool() == Some(true) { ", tagged" } else { "" },
    );
    out.push_str(&render_page(
        &state["objects"],
        &state["layout"],
        include_paths,
    ));
    for p in state["pages"].as_array().into_iter().flatten() {
        out.push('\n');
        out.push_str(&render_page(&p["objects"], &p["layout"], include_paths));
    }
    out
}

/// Human-readable lines for the engine's per-edit note, empty when nothing is worth saying.
fn describe_note(index: usize, op: &str, note: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let at = format!("edit {} ({op})", index + 1);
    if let Some(ids) = note["ids"].as_array().filter(|_| op == "duplicate") {
        let ids: Vec<String> = ids.iter().map(|v| v.to_string()).collect();
        out.push(format!("{at}: copies have object ids {}", ids.join(", ")));
    }
    let missing = note["missing"].as_str().unwrap_or("");
    if !missing.is_empty() {
        out.push(format!(
            "{at}: characters no font could show were LEFT OUT: {missing:?}"
        ));
    }
    let substituted = note["substituted"].as_str().unwrap_or("");
    if !substituted.is_empty() {
        let fonts: Vec<&str> = note["fallback_fonts"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push(format!(
            "{at}: {substituted:?} set in fallback font {} (may look different)",
            fonts.join(", ")
        ));
    }
    let (before, after) = (note["lines_before"].as_u64(), note["lines_after"].as_u64());
    if let (Some(b), Some(a)) = (before, after) {
        if a != b {
            out.push(format!("{at}: block went from {b} to {a} line(s)"));
        }
    }
    if let Some(scale) = note["scale"].as_f64().filter(|s| *s < 0.999) {
        out.push(format!(
            "{at}: text condensed to {:.0}% width",
            scale * 100.0
        ));
    }
    if note["overlaps"].as_bool() == Some(true) {
        out.push(format!(
            "{at}: WARNING the text grew into other content; check the render"
        ));
    }
    if note["clipped"].as_bool() == Some(true) {
        out.push(format!(
            "{at}: WARNING part of the result is hidden by a clipping path"
        ));
    }
    if note["clip_expanded"].as_bool() == Some(true) || note["lifted"].as_bool() == Some(true) {
        out.push(format!(
            "{at}: taken out of its clip group so it shows in full"
        ));
    }
    out
}

/// Parses and resolves the `edits` array; image paths become absolute.
async fn parse_edits(
    params: &Value,
    context: &ToolContext,
) -> std::result::Result<Vec<PdfEditOp>, ToolOutput> {
    let Some(raw) = coerce_batch_array(params.get("edits")).filter(|a| !a.is_empty()) else {
        return Err(ToolOutput::text(
            "edits is required and must be a non-empty array",
            true,
        ));
    };
    let mut ops = Vec::with_capacity(raw.len());
    for (i, v) in raw.into_iter().enumerate() {
        let mut op: PdfEditOp = serde_json::from_value(v)
            .map_err(|e| ToolOutput::text(format!("edit {}: {e}", i + 1), true))?;
        if let PdfEditOp::ReplaceImage { image, .. } = &mut op {
            let full = resolve_with_scope(context, image)?;
            if let Some(blocked) = check_sensitive_path(image, &full, context).await {
                return Err(blocked);
            }
            if !full.is_file() {
                return Err(ToolOutput::text(
                    format!("edit {}: image file '{image}' does not exist", i + 1),
                    true,
                ));
            }
            *image = full.to_string_lossy().into_owned();
        }
        ops.push(op);
    }
    Ok(ops)
}

/// Wire name of an op, for notes.
fn op_name(op: &PdfEditOp) -> &'static str {
    match op {
        PdfEditOp::Delete { .. } => "delete",
        PdfEditOp::Move { .. } => "move",
        PdfEditOp::Fit { .. } => "fit",
        PdfEditOp::ReplaceLine { .. } => "replace_line",
        PdfEditOp::ReplaceBlock { .. } => "replace_block",
        PdfEditOp::ReplaceImage { .. } => "replace_image",
        PdfEditOp::Duplicate { .. } => "duplicate",
        PdfEditOp::Resize { .. } => "resize",
    }
}

/// The 1-based page whose content an op changes (a duplicate's target page).
fn op_page(op: &PdfEditOp) -> u32 {
    match op {
        PdfEditOp::Duplicate {
            page, target_page, ..
        } => target_page.unwrap_or(*page),
        PdfEditOp::Delete { page, .. }
        | PdfEditOp::Move { page, .. }
        | PdfEditOp::Fit { page, .. }
        | PdfEditOp::ReplaceLine { page, .. }
        | PdfEditOp::ReplaceBlock { page, .. }
        | PdfEditOp::ReplaceImage { page, .. }
        | PdfEditOp::Resize { page, .. } => *page,
    }
}

async fn edit(params: Value, context: &ToolContext) -> Result<ToolOutput> {
    if context.permissions() == PermissionLevel::Chat {
        return Ok(ToolOutput::text(
            "PERMISSION_DENIED: File writes are not allowed in Chat mode.",
            true,
        ));
    }
    let path = params["path"].as_str().unwrap_or("");
    let source = match resolve_pdf(context, path).await {
        Ok(p) => p,
        Err(out) => return Ok(out),
    };
    let save_as = params["save_as"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let dest_display = save_as.unwrap_or(path);
    if let Some(violation) = check_write_scope(context, dest_display) {
        return Ok(violation);
    }
    let dest = match save_as {
        Some(target) => match resolve_pdf(context, target).await {
            Ok(p) => p,
            Err(out) => return Ok(out),
        },
        None => source.clone(),
    };
    let separate_dest = dest != source;
    if separate_dest && dest.exists() && !coerce_bool(&params["overwrite"]) {
        return Ok(ToolOutput::text(
            format!(
                "FILE_EXISTS: '{dest_display}' already exists. Pass overwrite: true to replace it."
            ),
            true,
        ));
    }
    let ops = match parse_edits(&params, context).await {
        Ok(o) => o,
        Err(out) => return Ok(out),
    };

    if context.needs_write_approval() {
        let approved = context
            .permission_broker
            .request(
                &context.event_tx,
                &context.task_id,
                PermissionOp::WriteFile(dest_display.to_string()),
            )
            .await;
        if !approved {
            return Ok(ToolOutput::text(
                "PERMISSION_DENIED: User denied PDF edit.",
                true,
            ));
        }
    }

    let snapshot = match std::fs::read(&source) {
        Ok(b) => b,
        Err(e) => {
            return Ok(ToolOutput::text(
                format!("Error reading '{path}': {e}"),
                true,
            ))
        }
    };
    // The worker reads the snapshot, not the live file, so the write below can
    // prove the result was computed from what is still on disk.
    let scratch = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            return Ok(ToolOutput::text(
                format!("Error creating scratch dir: {e}"),
                true,
            ))
        }
    };
    let snapshot_path = scratch.path().join("source.pdf");
    if let Err(e) = std::fs::write(&snapshot_path, &snapshot) {
        return Ok(ToolOutput::text(
            format!("Error writing scratch copy: {e}"),
            true,
        ));
    }
    let request = PdfEditRequest {
        path: snapshot_path.to_string_lossy().into_owned(),
        ops: ops.clone(),
        page: op_page(&ops[0]),
        want_pdf: true,
        pages: Vec::new(),
    };
    let outcome = match run_worker(request).await {
        Ok(o) => o,
        Err(e) => {
            return Ok(ToolOutput::text(
                format!("PDF_EDIT_FAILED: {e}. Nothing was written. Re-run pdf_inspect if the ids may be stale."),
                true,
            ))
        }
    };
    let Some(pdf) = outcome.pdf else {
        return Ok(ToolOutput::text(
            "PDF_EDIT_FAILED: the engine produced no document.",
            true,
        ));
    };
    let state: Value = serde_json::from_str(&outcome.state).unwrap_or(Value::Null);

    if let Some(parent) = dest.parent().filter(|_| separate_dest) {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return Ok(ToolOutput::text(
                format!("Error creating folder for '{dest_display}': {e}"),
                true,
            ));
        }
    }

    let written = guarded_write(context, &dest, dest_display, WriteTool::EditPdf, |_fresh| {
        if std::fs::read(&source).ok().as_deref() != Some(snapshot.as_slice()) {
            return Err(GuardedAbort::error(format!(
                "WRITE_CONFLICT: '{path}' changed while the edits were being applied. Nothing \
                 was written. Run pdf_inspect again and redo the edits."
            )));
        }
        let mut prepared = Prepared::new(pdf, ());
        prepared.invalidate_reads = true;
        Ok(prepared)
    })
    .await;
    if let Err(abort) = written {
        return Ok(abort.into_output());
    }

    let mut out = format!(
        "Applied {} edit(s) to '{path}' and saved to '{dest_display}'.\n",
        ops.len()
    );
    if state["info"]["signed"].as_bool() == Some(true) {
        out.push_str("Note: the document was digitally signed; the signature is now invalid.\n");
    }
    let notes = state["notes"].as_array().cloned().unwrap_or_default();
    for (i, (op, note)) in ops.iter().zip(notes.iter()).enumerate() {
        for line in describe_note(i, op_name(op), note) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    let touched: Vec<u32> = ops
        .iter()
        .map(op_page)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let pages = touched
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    out.push_str(&format!(
        "Verify visually with read_file(path: '{dest_display}', pages: \"{pages}\").\n\n\
         Current structure of the touched page(s); use THESE ids for further edits:\n"
    ));
    match inspect_pages(&dest, dest_display, &touched, false).await {
        Ok(view) => out.push_str(&view),
        Err(e) => out.push_str(&format!("(could not re-read the saved file: {e})")),
    }
    Ok(ToolOutput::text(out, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &[u8] = include_bytes!("testdata/pdf_edit_fixture.pdf");

    fn project() -> (tempfile::TempDir, ToolContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("doc.pdf"), FIXTURE).unwrap();
        let (ctx, _rx) = ToolContext::new_test(dir.path().to_path_buf());
        (dir, ctx)
    }

    #[test]
    fn parses_page_specs() {
        assert_eq!(parse_pages("2").unwrap(), [2]);
        assert_eq!(parse_pages("1, 3-4,3").unwrap(), [1, 3, 4]);
        assert!(parse_pages("0").is_err());
        assert!(parse_pages("4-2").is_err());
        assert!(parse_pages("1-50").is_err());
    }

    #[tokio::test]
    async fn inspect_lists_blocks_lines_and_images() {
        let (_dir, ctx) = project();
        let out = execute("pdf_inspect", json!({"path": "doc.pdf"}), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("1 page(s)"), "{}", out.content);
        assert!(
            out.content.contains("\"First line of text Second line\""),
            "{}",
            out.content
        );
        assert!(out.content.contains("line 2 "), "{}", out.content);
        assert!(
            out.content.contains("- image 1 [50,600,150,680]"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn edit_overwrites_in_place_and_returns_fresh_ids() {
        let (dir, ctx) = project();
        let out = execute(
            "pdf_edit",
            json!({"path": "doc.pdf", "edits": [
                {"op": "replace_line", "page": 1, "id": 2, "text": "First line of new text"},
                {"op": "move", "page": 1, "id": 1, "dx": 200, "dy": -50}
            ]}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("Applied 2 edit(s)"), "{}", out.content);
        assert!(
            out.content.contains("First line of new text"),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("- image 1 [250,550,350,630]"),
            "{}",
            out.content
        );
        assert_ne!(std::fs::read(dir.path().join("doc.pdf")).unwrap(), FIXTURE);
    }

    #[tokio::test]
    async fn save_as_keeps_the_source_and_refuses_to_clobber() {
        let (dir, ctx) = project();
        let args = json!({"path": "doc.pdf", "save_as": "out/filled.pdf", "edits": [
            {"op": "replace_block", "page": 1, "id": 2, "text": "Jane Doe", "overflow": "shrink"}
        ]});
        let out = execute("pdf_edit", args.clone(), &ctx).await.unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read(dir.path().join("doc.pdf")).unwrap(), FIXTURE);
        assert!(dir.path().join("out/filled.pdf").is_file());

        let again = execute("pdf_edit", args, &ctx).await.unwrap();
        assert!(
            again.is_error && again.content.starts_with("FILE_EXISTS"),
            "{}",
            again.content
        );
    }

    #[tokio::test]
    async fn replaces_an_image_from_a_png_file() {
        let (dir, ctx) = project();
        ::image::RgbaImage::from_pixel(8, 4, ::image::Rgba([255, 0, 0, 255]))
            .save(dir.path().join("logo.png"))
            .unwrap();
        let out = execute(
            "pdf_edit",
            json!({"path": "doc.pdf", "edits": [
                {"op": "replace_image", "page": 1, "id": 1, "image": "logo.png"}
            ]}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("8x4 px"), "{}", out.content);
    }

    #[tokio::test]
    async fn duplicates_a_line_and_retypes_the_copy() {
        let (dir, ctx) = project();
        let inspect = execute("pdf_inspect", json!({"path": "doc.pdf"}), &ctx)
            .await
            .unwrap();
        assert!(inspect.content.contains("runs ["), "{}", inspect.content);
        let out = execute(
            "pdf_edit",
            json!({"path": "doc.pdf", "edits": [
                {"op": "duplicate", "page": 1, "ids": [2], "dx": 0, "dy": -100}
            ]}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let new_id: u32 = out
            .content
            .split("copies have object ids ")
            .nth(1)
            .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("{}", out.content));
        assert!(new_id > 2, "{}", out.content);
        assert!(
            out.content.contains(&format!(
                "- block {new_id} [72,397,153,409] left Helvetica 12pt"
            )),
            "{}",
            out.content
        );
        let retyped = execute(
            "pdf_edit",
            json!({"path": "doc.pdf", "edits": [
                {"op": "replace_line", "page": 1, "id": new_id, "text": "Copied and retyped"}
            ]}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!retyped.is_error, "{}", retyped.content);
        assert!(
            retyped.content.contains("\"Copied and retyped\""),
            "{}",
            retyped.content
        );
        assert!(
            retyped
                .content
                .contains("\"First line of text Second line\""),
            "{}",
            retyped.content
        );
        assert_ne!(std::fs::read(dir.path().join("doc.pdf")).unwrap(), FIXTURE);
    }

    #[tokio::test]
    async fn failed_edit_writes_nothing() {
        let (dir, ctx) = project();
        let out = execute(
            "pdf_edit",
            json!({"path": "doc.pdf", "edits": [
                {"op": "delete", "page": 1, "id": 1},
                {"op": "delete", "page": 1, "id": 99}
            ]}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            out.is_error && out.content.contains("edit 2"),
            "{}",
            out.content
        );
        assert_eq!(std::fs::read(dir.path().join("doc.pdf")).unwrap(), FIXTURE);

        let bad = execute(
            "pdf_edit",
            json!({"path": "doc.pdf", "edits": [{"op": "zap", "page": 1, "id": 1}]}),
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            bad.is_error && bad.content.starts_with("edit 1:"),
            "{}",
            bad.content
        );
    }
}
