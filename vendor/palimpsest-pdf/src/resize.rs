//! Resizing: scaling an object to a new box, and re-wrapping a text area to a new width.

use crate::doc::Document;
use crate::geom::{Matrix, Rect};
use crate::interp::RawKind;
use crate::model::{json_rect, ObjId};
use crate::text::Area;
use crate::{Error, Result};

/// The point of an object's box that stays where it is while the box is resized.
/// "Top" is the side with the larger y in page space, which a viewer shows on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoxAnchor {
    TopLeft,
    Top,
    TopRight,
    Left,
    Center,
    Right,
    #[default]
    BottomLeft,
    Bottom,
    BottomRight,
}

impl BoxAnchor {
    /// The point as fractions of the box, from its left and from its bottom.
    pub fn fractions(&self) -> (f64, f64) {
        match self {
            BoxAnchor::TopLeft => (0.0, 1.0),
            BoxAnchor::Top => (0.5, 1.0),
            BoxAnchor::TopRight => (1.0, 1.0),
            BoxAnchor::Left => (0.0, 0.5),
            BoxAnchor::Center => (0.5, 0.5),
            BoxAnchor::Right => (1.0, 0.5),
            BoxAnchor::BottomLeft => (0.0, 0.0),
            BoxAnchor::Bottom => (0.5, 0.0),
            BoxAnchor::BottomRight => (1.0, 0.0),
        }
    }

    /// A stable lower-case name, used in JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            BoxAnchor::TopLeft => "top_left",
            BoxAnchor::Top => "top",
            BoxAnchor::TopRight => "top_right",
            BoxAnchor::Left => "left",
            BoxAnchor::Center => "center",
            BoxAnchor::Right => "right",
            BoxAnchor::BottomLeft => "bottom_left",
            BoxAnchor::Bottom => "bottom",
            BoxAnchor::BottomRight => "bottom_right",
        }
    }

    /// Reads a name: `top_left` (also `top-left`, `topleft`), or a compass point such as `nw`.
    pub fn parse(name: &str) -> Option<BoxAnchor> {
        let name: String = name
            .chars()
            .filter(|c| !matches!(c, '_' | '-' | ' '))
            .flat_map(char::to_lowercase)
            .collect();
        Some(match name.as_str() {
            "topleft" | "nw" => BoxAnchor::TopLeft,
            "top" | "topcenter" | "n" => BoxAnchor::Top,
            "topright" | "ne" => BoxAnchor::TopRight,
            "left" | "centerleft" | "middleleft" | "w" => BoxAnchor::Left,
            "center" | "centre" | "middle" | "c" => BoxAnchor::Center,
            "right" | "centerright" | "middleright" | "e" => BoxAnchor::Right,
            "bottomleft" | "sw" => BoxAnchor::BottomLeft,
            "bottom" | "bottomcenter" | "s" => BoxAnchor::Bottom,
            "bottomright" | "se" => BoxAnchor::BottomRight,
            _ => return None,
        })
    }
}

/// How a text object takes a new size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResizeMode {
    /// The text is scaled with its box: the font size follows the height and the
    /// horizontal scale (`Tz`) follows the width. Line breaks stay as they are.
    #[default]
    Scale,
    /// The text keeps its font size and is re-wrapped into the new width, as a text
    /// area does. The height follows from the number of lines; the height asked for
    /// is not used.
    Reflow,
}

impl ResizeMode {
    /// A stable lower-case name, used in JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            ResizeMode::Scale => "scale",
            ResizeMode::Reflow => "reflow",
        }
    }
}

/// How much text a resize of a text run takes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextScope {
    /// The whole block the run belongs to: the text area.
    #[default]
    Block,
    /// The run's line.
    Line,
    /// The run alone.
    Run,
}

/// Options for [`Document::resize_object`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ResizeOptions {
    /// Scale by the same factor in both directions: the largest that fits the new box.
    pub keep_aspect: bool,
    /// Applies to text only; images and vector paths are always scaled.
    pub mode: ResizeMode,
    /// Applies to text in [`ResizeMode::Scale`]; re-wrapping always takes the block.
    pub scope: TextScope,
}

/// The outcome of [`Document::resize_object`].
#[derive(Debug, Clone, PartialEq)]
pub struct Resized {
    /// The id the resize was asked for.
    pub id: ObjId,
    /// The box of everything that was resized, afterwards, in page space.
    pub bbox: Rect,
    /// The same box before the resize.
    pub before: Rect,
    /// Every object that was resized, with its box afterwards.
    pub objects: Vec<(ObjId, Rect)>,
    pub mode: ResizeMode,
    /// An object left a clipping path and was moved out of that clip group.
    pub lifted: bool,
    /// An object now extends past a clipping path it could not leave; part of it is hidden.
    pub clipped: bool,
    /// Re-wrapped text now reaches into other text.
    pub overlaps: bool,
    /// Lines of the text area before and after; both zero for images and paths.
    pub lines_before: usize,
    pub lines_after: usize,
}

impl Resized {
    /// Serialises the outcome as JSON.
    pub fn to_json(&self) -> String {
        let mut out = format!("{{\"id\":{},\"bbox\":", self.id);
        json_rect(&mut out, &self.bbox);
        out.push_str(",\"before\":");
        json_rect(&mut out, &self.before);
        out.push_str(",\"objects\":[");
        for (i, (id, bbox)) in self.objects.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!("{{\"id\":{id},\"bbox\":"));
            json_rect(&mut out, bbox);
            out.push('}');
        }
        out.push_str(&format!(
            "],\"mode\":\"{}\",\"lifted\":{},\"clipped\":{},\"overlaps\":{},\"lines_before\":{},\"lines_after\":{}}}",
            self.mode.as_str(),
            self.lifted,
            self.clipped,
            self.overlaps,
            self.lines_before,
            self.lines_after
        ));
        out
    }
}

/// The box around a list of boxes.
fn union(boxes: impl Iterator<Item = Rect>) -> Option<Rect> {
    boxes.reduce(|a, b| a.union(&b))
}

impl Document {
    /// Resizes an object to `new_w` by `new_h` points, keeping the `anchor` point of
    /// its box where it is.
    ///
    /// An image or a vector path is scaled through its transformation matrix. For a
    /// text run the object is, by default, the whole text area the run belongs to
    /// (see [`TextScope`]): it is scaled through font size and horizontal scale, or,
    /// with [`ResizeMode::Reflow`], re-wrapped into the new width at its own size.
    /// The resize is one step of the undo history.
    pub fn resize_object(
        &mut self,
        page: u32,
        id: ObjId,
        new_w: f64,
        new_h: f64,
        anchor: BoxAnchor,
        options: &ResizeOptions,
    ) -> Result<Resized> {
        let index = self.locate(page, id)?;
        if !(new_w.is_finite() && new_h.is_finite() && new_w > 0.0 && new_h > 0.0) {
            return Err(Error::Unsupported(
                "the new width and height must be positive".into(),
            ));
        }
        let state = self.state(page)?;
        let is_text = matches!(
            state.interp.items.get(index).map(|i| &i.kind),
            Some(RawKind::Text(_))
        );
        let layout = state.layout();
        let line = layout.line_of_run(index).filter(|_| is_text);
        let reflow = options.mode == ResizeMode::Reflow && line.is_some();
        let run_of = |li: &usize| layout.lines[*li].runs.iter().map(|r| r.index as usize);
        let scope = if reflow {
            TextScope::Block
        } else {
            options.scope
        };
        let indices: Vec<usize> = match (line, scope) {
            (Some(li), TextScope::Block) => layout
                .blocks
                .iter()
                .find(|b| b.lines.contains(&li))
                .map_or_else(
                    || vec![index],
                    |b| b.lines.iter().flat_map(run_of).collect(),
                ),
            (Some(li), TextScope::Line) => run_of(&li).collect(),
            _ => vec![index],
        };
        let boxes: Vec<(ObjId, Rect)> = indices
            .iter()
            .filter_map(|i| state.objects.objects.get(*i))
            .map(|o| (o.id, o.bbox))
            .collect();
        let before = union(boxes.iter().map(|b| b.1)).ok_or(Error::NoSuchObject { page, id })?;
        let (fx, fy) = anchor.fractions();
        let mut out = Resized {
            id,
            bbox: before,
            before,
            objects: Vec::new(),
            mode: if reflow {
                ResizeMode::Reflow
            } else {
                ResizeMode::Scale
            },
            lifted: false,
            clipped: false,
            overlaps: false,
            lines_before: 0,
            lines_after: 0,
        };
        if reflow {
            let area = Area {
                w: new_w,
                h: new_h,
                fx,
                fy,
            };
            let edit = self.reflow(page, index, &area)?;
            out.lifted = edit.clip_expanded;
            out.clipped = edit.clipped;
            out.overlaps = edit.overlaps;
            (out.lines_before, out.lines_after) = (edit.lines_before, edit.lines_after);
        } else {
            // A hairline has no extent across itself; it keeps that direction as it is.
            let ratio = |new: f64, old: f64| (old > 1e-9).then(|| new / old);
            let (sx, sy) = match (
                ratio(new_w, before.width()),
                ratio(new_h, before.height()),
                options.keep_aspect,
            ) {
                (None, None, _) => {
                    return Err(Error::Unsupported("the object has no size to scale".into()))
                }
                (Some(x), Some(y), true) => (x.min(y), x.min(y)),
                (Some(s), None, true) | (None, Some(s), true) => (s, s),
                (x, y, false) => (x.unwrap_or(1.0), y.unwrap_or(1.0)),
            };
            if sx != 1.0 || sy != 1.0 {
                let (ax, ay) = (
                    before.x0 + fx * before.width(),
                    before.y0 + fy * before.height(),
                );
                let m = Matrix([sx, 0.0, 0.0, sy, ax * (1.0 - sx), ay * (1.0 - sy)]);
                let placement = self.transform_all("resize", page, &indices, &m)?;
                (out.lifted, out.clipped) = (placement.lifted, placement.clipped);
            }
        }
        let mut ids: Vec<ObjId> = boxes.iter().map(|b| b.0).collect();
        if reflow {
            // Lines that were added are painted by show operations of their own, with
            // new ids: the area is every block that holds one of the original runs.
            let layout = self.page_layout(page)?;
            let held = |b: &&crate::TextBlock| {
                let mut runs = b.lines.iter().flat_map(|l| &l.runs);
                runs.any(|r| ids.contains(r))
            };
            let all = layout.blocks.iter().filter(held);
            let runs: Vec<ObjId> = all
                .flat_map(|b| b.lines.iter().flat_map(|l| l.runs.iter().copied()))
                .collect();
            if !runs.is_empty() {
                ids = runs;
            }
        }
        let after = self.page_objects(page)?;
        out.objects = ids
            .iter()
            .filter_map(|id| after.objects.iter().find(|o| o.id == *id))
            .map(|o| (o.id, o.bbox))
            .collect();
        out.bbox = union(out.objects.iter().map(|o| o.1)).unwrap_or(before);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;
    use crate::{PageObject, TextOptions};

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn same(a: Rect, b: Rect) -> bool {
        close(a.x0, b.x0) && close(a.y0, b.y0) && close(a.x1, b.x1) && close(a.y1, b.y1)
    }

    fn objects(doc: &mut Document) -> Vec<PageObject> {
        doc.page_objects(1).unwrap().objects.clone()
    }

    fn text_id(doc: &mut Document, text: &str) -> ObjId {
        let found = objects(doc)
            .into_iter()
            .find(|o| o.as_text().is_some_and(|t| t.text == text));
        found.unwrap().id
    }

    fn content(doc: &mut Document) -> String {
        let page = doc.page_id(1).unwrap();
        String::from_utf8_lossy(&doc.page_content(page)).into_owned()
    }

    #[test]
    fn reads_anchor_names() {
        assert_eq!(BoxAnchor::parse("top-left"), Some(BoxAnchor::TopLeft));
        assert_eq!(BoxAnchor::parse("NE"), Some(BoxAnchor::TopRight));
        assert_eq!(BoxAnchor::parse("centre"), Some(BoxAnchor::Center));
        assert_eq!(BoxAnchor::parse("sideways"), None);
        for a in [
            BoxAnchor::TopLeft,
            BoxAnchor::Top,
            BoxAnchor::TopRight,
            BoxAnchor::Left,
            BoxAnchor::Center,
            BoxAnchor::Right,
            BoxAnchor::BottomLeft,
            BoxAnchor::Bottom,
            BoxAnchor::BottomRight,
        ] {
            assert_eq!(BoxAnchor::parse(a.as_str()), Some(a));
        }
    }

    #[test]
    fn longer_text_leaves_the_clip_of_its_cell() {
        let mut doc = Document::from_bytes(&fixtures::cell()).unwrap();
        let before = objects(&mut doc);
        let id = text_id(&mut doc, "frog");
        let edit = doc
            .replace_line(1, id, "tiger", &TextOptions::default())
            .unwrap();
        assert!(edit.clip_expanded && !edit.clipped, "{edit:?}");
        assert!(edit.to_json().contains("\"clip_expanded\":true"));
        let after = objects(&mut doc);
        let run = after.iter().find(|o| o.id == id).unwrap();
        assert_eq!(run.as_text().unwrap().text, "tiger");
        // "tiger" is 23.34pt wide: it ends past the clip's edge at x 121.
        assert!(
            close(run.bbox.x0, 100.0) && run.bbox.x1 > 123.0,
            "{:?}",
            run.bbox
        );
        // The run is painted after its old clip group, in a group of its own.
        let stream = content(&mut doc);
        let (clip, shown) = (stream.find("re W n").unwrap(), stream.rfind("TJ").unwrap());
        let closed = stream[clip..].find(" Q").unwrap() + clip;
        assert!(shown > closed, "{stream}");
        // Everything else is where it was, and the result survives a save.
        for o in before.iter().filter(|o| o.id != id) {
            assert_eq!(after.iter().find(|a| a.id == o.id), Some(o));
        }
        let mut again = Document::from_bytes(&doc.save().unwrap()).unwrap();
        let reread = objects(&mut again);
        let run = reread
            .iter()
            .find(|o| o.as_text().is_some_and(|t| t.text == "tiger"));
        assert!(run.is_some_and(|r| r.bbox.x1 > 123.0));
        assert_eq!(doc.undo(), Some(1));
        assert_eq!(objects(&mut doc), before);
        // Text that still fits stays inside its clip.
        let edit = doc
            .replace_line(1, id, "fog", &TextOptions::default())
            .unwrap();
        assert!(!edit.clip_expanded && !edit.clipped);
    }

    #[test]
    fn a_clip_that_already_cuts_the_text_keeps_it() {
        let mut doc = Document::from_bytes(&fixtures::tight_clip()).unwrap();
        let id = text_id(&mut doc, "Halved");
        let edit = doc
            .replace_line(1, id, "Halved again", &TextOptions::default())
            .unwrap();
        assert!(edit.clipped && !edit.clip_expanded, "{edit:?}");
    }

    #[test]
    fn scales_an_image_about_each_anchor() {
        let cases = [
            (BoxAnchor::BottomLeft, Rect::new(50.0, 600.0, 250.0, 640.0)),
            (BoxAnchor::TopRight, Rect::new(-50.0, 640.0, 150.0, 680.0)),
            (BoxAnchor::Center, Rect::new(0.0, 620.0, 200.0, 660.0)),
            (BoxAnchor::Top, Rect::new(0.0, 640.0, 200.0, 680.0)),
            (BoxAnchor::Left, Rect::new(50.0, 620.0, 250.0, 660.0)),
        ];
        for (anchor, want) in cases {
            let mut doc = Document::from_bytes(&fixtures::rich()).unwrap();
            let before = objects(&mut doc);
            let id = before[0].id;
            assert_eq!(before[0].bbox, Rect::new(50.0, 600.0, 150.0, 680.0));
            let r = doc
                .resize_object(1, id, 200.0, 40.0, anchor, &ResizeOptions::default())
                .unwrap();
            assert!(same(r.bbox, want), "{anchor:?}: {:?}", r.bbox);
            assert_eq!((r.before, r.objects.len()), (before[0].bbox, 1));
            let after = objects(&mut doc);
            assert!(same(after[0].bbox, want));
            assert_eq!(&after[1..], &before[1..]);
            assert_eq!(doc.history(), ["resize"]);
            assert_eq!(doc.undo(), Some(1));
            assert_eq!(objects(&mut doc), before);
            assert_eq!(doc.redo(), Some(1));
            assert!(same(objects(&mut doc)[0].bbox, want));
        }
    }

    #[test]
    fn keeps_the_aspect_ratio_when_asked() {
        let mut doc = Document::from_bytes(&fixtures::rich()).unwrap();
        let id = objects(&mut doc)[0].id;
        let options = ResizeOptions {
            keep_aspect: true,
            ..ResizeOptions::default()
        };
        // 100 x 80 into 300 x 120: the height allows 1.5 times, the width three.
        let r = doc
            .resize_object(1, id, 300.0, 120.0, BoxAnchor::BottomLeft, &options)
            .unwrap();
        assert!(
            same(r.bbox, Rect::new(50.0, 600.0, 200.0, 720.0)),
            "{:?}",
            r.bbox
        );
        assert_eq!(
            r.to_json(),
            "{\"id\":1,\"bbox\":[50,600,200,720],\"before\":[50,600,150,680],\"objects\":[{\"id\":1,\"bbox\":[50,600,200,720]}],\"mode\":\"scale\",\"lifted\":false,\"clipped\":false,\"overlaps\":false,\"lines_before\":0,\"lines_after\":0}"
        );
    }

    #[test]
    fn scales_a_text_area_through_font_size_and_horizontal_scale() {
        let mut doc = Document::from_bytes(&fixtures::paragraph()).unwrap();
        let before = objects(&mut doc);
        let id = before[1].id;
        let block: Vec<&PageObject> = before[..3].iter().collect();
        let area = union(block.iter().map(|o| o.bbox)).unwrap();
        let r = doc
            .resize_object(
                1,
                id,
                area.width() * 0.5,
                area.height() * 1.5,
                BoxAnchor::TopLeft,
                &ResizeOptions::default(),
            )
            .unwrap();
        assert_eq!(r.objects.len(), 3);
        let want = Rect::new(
            area.x0,
            area.y1 - area.height() * 1.5,
            area.x0 + area.width() * 0.5,
            area.y1,
        );
        assert!(same(r.bbox, want), "{:?} vs {want:?}", r.bbox);
        let after = objects(&mut doc);
        for (old, new) in before[..3].iter().zip(&after[..3]) {
            let (a, b) = (old.as_text().unwrap(), new.as_text().unwrap());
            assert_eq!((old.id, &a.text), (new.id, &b.text));
            assert!(close(b.size, 18.0), "size {}", b.size);
            assert!(close(new.bbox.width(), old.bbox.width() * 0.5));
            assert_eq!(a.glyphs.len(), b.glyphs.len());
        }
        // The other blocks are untouched, and the text state is put back for them.
        assert_eq!(&after[3..], &before[3..]);
        let stream = content(&mut doc);
        assert!(
            stream.contains("18 Tf") && stream.contains("Tz"),
            "{stream}"
        );
        let mut again = Document::from_bytes(&doc.save().unwrap()).unwrap();
        assert_eq!(objects(&mut again), after);
        assert_eq!(doc.history(), ["resize"]);
        assert_eq!(doc.undo(), Some(1));
        assert_eq!(objects(&mut doc), before);
    }

    #[test]
    fn scales_one_run_and_leaves_the_text_after_it_in_place() {
        let mut doc = Document::from_bytes(&fixtures::rich()).unwrap();
        let before = objects(&mut doc);
        let id = text_id(&mut doc, "Alpha ");
        let old = before.iter().find(|o| o.id == id).unwrap().bbox;
        let options = ResizeOptions {
            scope: TextScope::Run,
            ..ResizeOptions::default()
        };
        let r = doc
            .resize_object(
                1,
                id,
                old.width() * 2.0,
                old.height() * 2.0,
                BoxAnchor::BottomLeft,
                &options,
            )
            .unwrap();
        assert_eq!(r.objects.len(), 1);
        assert!(close(r.bbox.width(), old.width() * 2.0) && close(r.bbox.x0, old.x0));
        let after = objects(&mut doc);
        for (a, b) in before.iter().zip(&after).filter(|(a, _)| a.id != id) {
            assert_eq!(a.id, b.id);
            assert_eq!(a.as_text().map(|t| &t.text), b.as_text().map(|t| &t.text));
            assert!(same(a.bbox, b.bbox), "{:?} moved to {:?}", a.bbox, b.bbox);
        }
    }

    #[test]
    fn rewraps_a_text_area_into_a_new_width() {
        let mut doc = Document::from_bytes(&fixtures::paragraph()).unwrap();
        let before = objects(&mut doc);
        let layout = doc.page_layout(1).unwrap();
        let block = layout.blocks[0].clone();
        assert_eq!(block.lines.len(), 3);
        let options = ResizeOptions {
            mode: ResizeMode::Reflow,
            ..ResizeOptions::default()
        };
        let narrow = doc
            .resize_object(1, block.id, 150.0, 10.0, BoxAnchor::TopLeft, &options)
            .unwrap();
        assert_eq!(narrow.mode, ResizeMode::Reflow);
        assert_eq!(narrow.lines_before, 3);
        assert!(narrow.lines_after > 3, "{narrow:?}");
        assert!(narrow.bbox.width() <= 150.5 && close(narrow.bbox.x0, block.bbox.x0));
        // The top edge holds, the block grows downwards, and it now reaches the block below.
        assert!(close(narrow.bbox.y1, block.bbox.y1) && narrow.bbox.y0 < block.bbox.y0);
        assert!(narrow.overlaps);
        let reflowed = doc.page_layout(1).unwrap();
        let now = reflowed.blocks.iter().find(|b| b.id == block.id).unwrap();
        assert_eq!(now.text, block.text);
        assert_eq!(now.lines.len(), narrow.lines_after);
        assert!(
            same(narrow.bbox, now.bbox),
            "{:?} vs {:?}",
            narrow.bbox,
            now.bbox
        );
        let last = now.lines.last().unwrap();
        assert!(narrow.objects.iter().any(|(id, _)| *id == last.id));
        for l in &now.lines {
            assert!(
                close(l.size, 12.0) && l.bbox.x1 <= block.bbox.x0 + 150.5,
                "{l:?}"
            );
        }
        assert_eq!(doc.history(), ["resize"]);
        assert_eq!(doc.undo(), Some(1));
        assert_eq!(objects(&mut doc), before);

        // Wider: fewer lines, and a bottom anchor keeps the last baseline where it was.
        let wide = doc
            .resize_object(1, block.id, 480.0, 10.0, BoxAnchor::BottomLeft, &options)
            .unwrap();
        assert_eq!((wide.lines_before, wide.lines_after), (3, 2));
        assert!(close(wide.bbox.y0, block.bbox.y0), "{:?}", wide.bbox);
        assert!(wide.bbox.y1 < block.bbox.y1 - 10.0);
        let mut again = Document::from_bytes(&doc.save().unwrap()).unwrap();
        let saved = again.page_layout(1).unwrap();
        let kept = saved.blocks.iter().find(|b| b.text == block.text).unwrap();
        assert_eq!(kept.lines.len(), 2);
    }

    #[test]
    fn lists_and_resizes_vector_paths() {
        let mut doc = Document::from_bytes(&fixtures::shapes()).unwrap();
        let before = objects(&mut doc);
        let paths: Vec<&PageObject> = before.iter().filter(|o| o.as_path().is_some()).collect();
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0].bbox, Rect::new(100.0, 600.0, 180.0, 640.0));
        assert_eq!(paths[1].bbox, Rect::new(300.0, 600.0, 360.0, 650.0));
        let (fill, stroke) = (paths[0].as_path().unwrap(), paths[1].as_path().unwrap());
        assert!(fill.fill && !fill.stroke && stroke.stroke && !stroke.fill);
        let options = ResizeOptions::default();
        let r = doc
            .resize_object(
                1,
                paths[1].id,
                120.0,
                25.0,
                BoxAnchor::BottomRight,
                &options,
            )
            .unwrap();
        assert!(
            same(r.bbox, Rect::new(240.0, 600.0, 360.0, 625.0)),
            "{:?}",
            r.bbox
        );
        // A hairline has no height to scale; only its length changes.
        let rule = paths[2];
        assert_eq!(rule.bbox, Rect::new(72.0, 550.0, 400.0, 550.0));
        let r = doc
            .resize_object(1, rule.id, 164.0, 5.0, BoxAnchor::Left, &options)
            .unwrap();
        assert!(
            same(r.bbox, Rect::new(72.0, 550.0, 236.0, 550.0)),
            "{:?}",
            r.bbox
        );
        let after = objects(&mut doc);
        assert_eq!(after[0], before[0]);
        assert_eq!(after.last(), before.last());
        doc.translate(1, paths[0].id, 10.0, 10.0).unwrap();
        doc.delete(1, paths[0].id).unwrap();
        assert_eq!(objects(&mut doc).len(), before.len() - 1);
        let mut again = Document::from_bytes(&doc.save().unwrap()).unwrap();
        assert_eq!(objects(&mut again).len(), before.len() - 1);
        while doc.undo().is_some() {}
        assert_eq!(objects(&mut doc), before);
    }

    #[test]
    fn a_resized_object_leaves_a_clip_it_outgrows() {
        let mut doc = Document::from_bytes(&fixtures::clipped()).unwrap();
        let id = objects(&mut doc)[0].id;
        let r = doc
            .resize_object(
                1,
                id,
                200.0,
                160.0,
                BoxAnchor::BottomLeft,
                &ResizeOptions::default(),
            )
            .unwrap();
        assert!(r.lifted && !r.clipped);
        assert!(
            same(r.bbox, Rect::new(50.0, 600.0, 250.0, 760.0)),
            "{:?}",
            r.bbox
        );
    }

    #[test]
    fn rejects_sizes_and_ids_that_make_no_sense() {
        let mut doc = Document::from_bytes(&fixtures::rich()).unwrap();
        let id = objects(&mut doc)[0].id;
        let options = ResizeOptions::default();
        for (w, h) in [
            (0.0, 10.0),
            (10.0, -1.0),
            (f64::NAN, 10.0),
            (10.0, f64::INFINITY),
        ] {
            assert!(matches!(
                doc.resize_object(1, id, w, h, BoxAnchor::Center, &options),
                Err(Error::Unsupported(_))
            ));
        }
        assert!(matches!(
            doc.resize_object(1, 999, 10.0, 10.0, BoxAnchor::Center, &options),
            Err(Error::NoSuchObject { .. })
        ));
        assert!(matches!(
            doc.resize_object(7, id, 10.0, 10.0, BoxAnchor::Center, &options),
            Err(Error::NoSuchPage(7))
        ));
        assert!(doc.history().is_empty());
        // The size it already has is not an edit.
        doc.resize_object(1, id, 100.0, 80.0, BoxAnchor::Center, &options)
            .unwrap();
        assert!(doc.history().is_empty());
    }
}
