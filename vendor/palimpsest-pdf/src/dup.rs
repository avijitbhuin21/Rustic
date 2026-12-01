//! Duplicating objects: copies of text runs, images and paths painted at an offset.
//!
//! A copy is a self-contained group appended to the end of the page's own content:
//! `q`, the clipping paths that visibly cut the original (moved with it), the matrix,
//! the graphics state and, for text, the text state, then the original operation's
//! bytes, then `Q`. Nothing already on the page is rewritten, so the original and every
//! other object keep their bytes, ids and look; the copies come last in paint order and
//! so take the next ids of the page, in the order they were asked for.

use std::collections::HashMap;

use lopdf::{Dictionary, Object, ObjectId};

use crate::content::{decode_name, lex, name_of, put_matrix_op, put_name, put_nums, Tok, K};
use crate::doc::{inherited, Document, Step};
use crate::edit::{core_quad, put_show, quad_bound, Fate, Splice};
use crate::geom::{Matrix, Rect};
use crate::interp::{
    ClipShape, EndState, RawKind, StreamKey, STATE_DASH, STATE_FILL, STATE_FILL_SPACE, STATE_GS,
    STATE_LINE_CAP, STATE_LINE_JOIN, STATE_LINE_WIDTH, STATE_MITER, STATE_SLOTS, STATE_STROKE,
    STATE_STROKE_SPACE,
};
use crate::model::{json_nums, ObjId};
use crate::util::{as_dict, get_dict, get_matrix, resolve};
use crate::{Error, Result};

/// The outcome of [`Document::duplicate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Duplicated {
    /// The ids of the copies on the target page, in the order the originals were given.
    pub ids: Vec<ObjId>,
    /// A copy would have been cut by a clipping path around its original, so it is
    /// painted outside that clip group. Copies are painted after everything else on the
    /// page, which can change what overlaps what.
    pub lifted: bool,
    /// Part of a copy is hidden: by a clipping path that cannot be left (a page-level
    /// clip), or because its original was already cut by its clip and the copy keeps
    /// the same cut.
    pub clipped: bool,
}

impl Duplicated {
    /// Serialises the outcome as JSON.
    pub fn to_json(&self) -> String {
        let ids: Vec<f64> = self.ids.iter().map(|&id| f64::from(id)).collect();
        let mut out = String::from("{\"ids\":");
        json_nums(&mut out, &ids);
        out.push_str(&format!(
            ",\"lifted\":{},\"clipped\":{}}}",
            self.lifted, self.clipped
        ));
        out
    }
}

/// A piece of a copy's content.
enum Part {
    /// Bytes written as they are.
    Lit(Vec<u8>),
    /// Bytes from a source stream; resource names in them are carried over to the target page.
    Src(StreamKey, Vec<u8>),
    /// A font selection, written as `/Name size Tf` with the name the font gets on the target page.
    Font {
        key: StreamKey,
        name: Vec<u8>,
        id: Option<ObjectId>,
        size: f64,
    },
    /// An `ExtGState` that puts every parameter back to its default, for a copy painted
    /// where an earlier `gs` is still in effect.
    ResetGs,
}

/// One copy, before resource names are settled.
struct Plan {
    parts: Vec<Part>,
    /// Maps pattern space of the original to the target page's default space, after the move.
    pattern: Matrix,
    kind: u8,
}

/// Resource categories a copy can refer to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Cat {
    Font,
    XObject,
    ExtGState,
    ColorSpace,
    Pattern,
    Shading,
}

impl Cat {
    fn key(self) -> &'static [u8] {
        match self {
            Cat::Font => b"Font",
            Cat::XObject => b"XObject",
            Cat::ExtGState => b"ExtGState",
            Cat::ColorSpace => b"ColorSpace",
            Cat::Pattern => b"Pattern",
            Cat::Shading => b"Shading",
        }
    }
}

/// Colour space names that need no resource.
fn device_space(name: &[u8]) -> bool {
    matches!(
        name,
        b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK" | b"Pattern" | b"G" | b"RGB" | b"CMYK"
    )
}

/// The resource names an operation sequence uses, as `(category, span of the name)`.
fn resource_names(bytes: &[u8]) -> Vec<(Cat, (u32, u32))> {
    let lexed = lex(bytes, usize::MAX);
    let mut out = Vec::new();
    for op in &lexed.ops {
        let args = lexed.args(op);
        let last_name = args.iter().rev().find_map(|t| match t {
            Tok::Name(sp) => Some(*sp),
            _ => None,
        });
        let found = match op.k {
            K::Tf => match args.first() {
                Some(Tok::Name(sp)) => Some((Cat::Font, *sp)),
                _ => None,
            },
            K::Gs => last_name.map(|sp| (Cat::ExtGState, sp)),
            K::Do => last_name.map(|sp| (Cat::XObject, sp)),
            K::Shade => last_name.map(|sp| (Cat::Shading, sp)),
            K::FillSpace | K::StrokeSpace => last_name
                .filter(|sp| !device_space(name_of(bytes, *sp)))
                .map(|sp| (Cat::ColorSpace, sp)),
            K::FillColor | K::StrokeColor
                if matches!(name_of(bytes, op.name), b"sc" | b"scn" | b"SC" | b"SCN") =>
            {
                match args.last() {
                    Some(Tok::Name(sp)) => Some((Cat::Pattern, *sp)),
                    _ => None,
                }
            }
            K::Inline => {
                for pair in args.windows(2) {
                    if let (Tok::Name(k), Tok::Name(v)) = (pair[0], pair[1]) {
                        if matches!(name_of(bytes, k), b"CS" | b"ColorSpace")
                            && !device_space(name_of(bytes, v))
                        {
                            out.push((Cat::ColorSpace, v));
                        }
                    }
                }
                None
            }
            _ => None,
        };
        out.extend(found);
    }
    out
}

/// How far a box sticks out of a clip on each side.
fn over(clip: &Rect, b: &Rect) -> [f64; 4] {
    [
        clip.x0 - b.x0,
        clip.y0 - b.y0,
        b.x1 - clip.x1,
        b.y1 - clip.y1,
    ]
    .map(|v| v.max(0.0))
}

/// Writes `cm` taking the CTM from `prev` to `next`, and makes `next` current.
fn put_step(out: &mut Vec<u8>, prev: &mut Matrix, next: Matrix) -> Result<()> {
    let inv = prev
        .invert()
        .ok_or_else(|| Error::Unsupported("a clipping path has no area".into()))?;
    put_matrix_op(out, &next.then(&inv), "cm");
    *prev = next;
    Ok(())
}

/// True when the last operation of `bytes` sets a colour without selecting a space.
fn sets_color_only(bytes: &[u8]) -> bool {
    let lexed = lex(bytes, 8);
    lexed
        .ops
        .last()
        .is_some_and(|op| matches!(name_of(bytes, op.name), b"sc" | b"scn" | b"SC" | b"SCN"))
}

/// A resource as one stream names it, with the pattern matrix it is used under.
type Memo = (Cat, StreamKey, Vec<u8>, [u64; 6]);

/// Carries resource names from the source page (or form) over to the target page.
struct Resolver {
    source_page: ObjectId,
    /// The target page's resources as they will be, with changed categories made direct.
    res: Dictionary,
    changed: bool,
    sources: HashMap<StreamKey, Option<Dictionary>>,
    names: HashMap<Memo, Vec<u8>>,
}

impl Document {
    /// Copies objects of `page` and paints the copies on `target_page`, moved by
    /// `(dx, dy)` points in page space. One step of the undo history.
    ///
    /// Each copy keeps the font, glyph codes and spacing, colour, graphics state, text
    /// matrix, rise, scale and image of its original; resources are reused, and when
    /// the copy comes from a form XObject or lands on another page they are added to
    /// the target page's resources under a name that does not clash. An object inside
    /// a form XObject is copied into the page's own content with the form's matrix
    /// applied; the form is not changed. Clipping paths that cut the original are
    /// painted again with the copy, so it looks the same; clips it merely stands inside
    /// are left behind (see [`Duplicated::lifted`]). In a tagged PDF each copy is
    /// marked as an `Artifact` and the structure tree is untouched.
    ///
    /// Copies are painted after everything else on the page and take the next unused
    /// ids of the target page, in the order of `ids`, so replaying the same edits on
    /// the same bytes gives the same ids. On error the document is unchanged.
    pub fn duplicate(
        &mut self,
        page: u32,
        ids: &[ObjId],
        target_page: u32,
        dx: f64,
        dy: f64,
    ) -> Result<Duplicated> {
        if ids.is_empty() {
            return Err(Error::Unsupported("no objects to duplicate".into()));
        }
        if !dx.is_finite() || !dy.is_finite() {
            return Err(Error::Unsupported(
                "the offset is not a finite number".into(),
            ));
        }
        let source_page = self.page_id(page)?;
        let target_id = self.page_id(target_page)?;
        let tagged = self.is_tagged();
        let (end, count, length, tgt_to_page) = {
            let t = self.state(target_page)?;
            let end = t
                .interp
                .end
                .clone()
                .filter(|_| !t.interp.truncated)
                .ok_or_else(|| {
                    Error::Unsupported("the target page exceeds a resource limit".into())
                })?;
            let length = t.interp.streams.first().map_or(0, |s| s.bytes.len()) as u32;
            (end, t.interp.items.len(), length, t.to_page)
        };
        let mut indices = Vec::with_capacity(ids.len());
        for &id in ids {
            indices.push(self.locate(page, id)?);
        }
        let singular = || Error::Unsupported("the page has no area".into());
        let tgt_to_user = tgt_to_page.invert().ok_or_else(singular)?;
        let shift = Matrix::translate(dx, dy);
        let (plans, lifted, clipped) =
            self.plan_copies(page, &indices, &shift, &tgt_to_user, &end, tagged)?;

        let saved_next = self.next_ids.get(&target_page).copied();
        let mut step = self.begin("duplicate", target_page);
        let built = self.build_copies(&mut step, source_page, target_id, &end, plans);
        let result = built.and_then(|(bytes, kinds)| {
            self.splice(
                &mut step,
                target_page,
                StreamKey::Page,
                vec![Splice {
                    start: length,
                    end: length,
                    bytes,
                    fate: Fate::Keep(0),
                }],
            )?;
            let state = self.state(target_page)?;
            let items = &state.interp.items;
            let fresh = items.get(count..).unwrap_or(&[]);
            let matches = fresh.len() == kinds.len()
                && fresh.iter().zip(&kinds).all(|(item, kind)| {
                    item.stream == 0
                        && *kind
                            == match item.kind {
                                RawKind::Text(_) => 0,
                                RawKind::Image(_) => 1,
                                RawKind::Path(_) => 2,
                            }
                });
            if !matches {
                return Err(Error::Unsupported(
                    "the copies did not read back as the objects they copy".into(),
                ));
            }
            Ok(state.objects.objects[count..]
                .iter()
                .map(|o| o.id)
                .collect())
        });
        match result {
            Ok(ids) => {
                self.commit(step);
                Ok(Duplicated {
                    ids,
                    lifted,
                    clipped,
                })
            }
            Err(e) => {
                self.rollback(step);
                match saved_next {
                    Some(next) => self.next_ids.insert(target_page, next),
                    None => self.next_ids.remove(&target_page),
                };
                Err(e)
            }
        }
    }

    /// Works out the content of each copy, with resource names still those of the source.
    #[allow(clippy::type_complexity)]
    fn plan_copies(
        &mut self,
        page: u32,
        indices: &[usize],
        shift: &Matrix,
        tgt_to_user: &Matrix,
        end: &EndState,
        tagged: bool,
    ) -> Result<(Vec<Plan>, bool, bool)> {
        let state = self.state(page)?;
        let src_to_user = state
            .to_page
            .invert()
            .ok_or_else(|| Error::Unsupported("the page has no area".into()))?;
        // Default user space of the source page to that of the target page, after the move.
        let u = state.to_page.then(shift).then(tgt_to_user);
        let unreadable =
            || Error::Unsupported("the object's content stream is not available".into());
        let key_of = |si: u32| {
            state
                .interp
                .streams
                .get(si as usize)
                .map(|s| s.key)
                .ok_or_else(unreadable)
        };
        let bytes_of = |si: u32, a: u32, b: u32| {
            state
                .interp
                .streams
                .get(si as usize)
                .and_then(|s| s.bytes.get(a as usize..b as usize))
                .map(<[u8]>::to_vec)
                .ok_or_else(unreadable)
        };
        let (mut lifted, mut clipped) = (false, false);
        let mut plans = Vec::with_capacity(indices.len());
        for &index in indices {
            let (Some(item), Some(object)) = (
                state.interp.items.get(index),
                state.objects.objects.get(index),
            ) else {
                return Err(unreadable());
            };
            let mut parts = Vec::new();
            if tagged {
                parts.push(Part::Lit(b"/Artifact BMC ".to_vec()));
            }
            let mut head = b" q ".to_vec();
            let mut prev = end.ctm;
            let now = quad_bound(&object.quad, &src_to_user);
            let next = quad_bound(&object.quad, &shift.then(&src_to_user));
            let core = core_quad(item, object);
            let core_now = quad_bound(&core, &src_to_user);
            let mut chain = Vec::new();
            let mut node = item.clip.as_deref();
            while let Some(n) = node {
                chain.push(n);
                node = n.parent.as_deref();
            }
            for n in chain.iter().rev() {
                // A clip whose edge runs along the original still shapes its antialiased
                // edge, so only a clip with a clear margin is left behind.
                if n.rect.contains(&now, -0.75) {
                    // The clip does not touch the original. The copy leaves it behind; say
                    // so when the copy, painted inside it, would have been cut.
                    let left = item.depth > 0 || n.group.is_some();
                    let (was, will) = (over(&n.rect, &now), over(&n.rect, &next));
                    if left && was.iter().zip(&will).any(|(a, b)| *b > *a + 0.5) {
                        lifted = true;
                    }
                    continue;
                }
                if !n.rect.contains(&core_now, 0.5) {
                    clipped = true;
                }
                for shape in &n.shapes {
                    match *shape {
                        ClipShape::Path {
                            stream,
                            start,
                            end: stop,
                            ctm,
                        } => {
                            put_step(&mut head, &mut prev, ctm.then(&u))?;
                            head.extend_from_slice(&bytes_of(stream, start, stop)?);
                            head.extend_from_slice(b" n ");
                        }
                        ClipShape::Rect { rect, ctm } => {
                            put_step(&mut head, &mut prev, ctm.then(&u))?;
                            put_nums(&mut head, &[rect.x0, rect.y0, rect.width(), rect.height()]);
                            head.extend_from_slice(b"re W n ");
                        }
                    }
                }
            }
            if let Some(c) = &end.clip {
                let landed = quad_bound(&core, &shift.then(tgt_to_user));
                if over(&c.rect, &landed).iter().any(|v| *v > 0.5) {
                    clipped = true;
                }
            }
            put_step(&mut head, &mut prev, item.ctm.then(&u))?;
            parts.push(Part::Lit(head));
            // The graphics state the original was painted with, and defaults for whatever
            // it did not set but the end of the page has changed.
            let changed = |s: usize| end.ops[s].is_some();
            for s in 0..STATE_SLOTS {
                if let Some((st, a, b)) = item.state[s] {
                    let mut bytes = bytes_of(st, a, b)?;
                    bytes.push(b' ');
                    parts.push(Part::Src(key_of(st)?, bytes));
                    continue;
                }
                let default: &[u8] = match s {
                    STATE_GS if changed(s) => {
                        parts.push(Part::ResetGs);
                        continue;
                    }
                    STATE_FILL_SPACE
                        if (changed(s) || changed(STATE_FILL))
                            && item.state[STATE_FILL].is_some_and(|(st, a, b)| {
                                bytes_of(st, a, b).is_ok_and(|v| sets_color_only(&v))
                            }) =>
                    {
                        b"/DeviceGray cs "
                    }
                    STATE_STROKE_SPACE
                        if (changed(s) || changed(STATE_STROKE))
                            && item.state[STATE_STROKE].is_some_and(|(st, a, b)| {
                                bytes_of(st, a, b).is_ok_and(|v| sets_color_only(&v))
                            }) =>
                    {
                        b"/DeviceGray CS "
                    }
                    STATE_FILL
                        if item.state[STATE_FILL_SPACE].is_none()
                            && (changed(s) || changed(STATE_FILL_SPACE)) =>
                    {
                        b"0 g "
                    }
                    STATE_STROKE
                        if item.state[STATE_STROKE_SPACE].is_none()
                            && (changed(s) || changed(STATE_STROKE_SPACE)) =>
                    {
                        b"0 G "
                    }
                    STATE_LINE_WIDTH if changed(s) => b"1 w ",
                    STATE_LINE_CAP if changed(s) => b"0 J ",
                    STATE_LINE_JOIN if changed(s) => b"0 j ",
                    STATE_MITER if changed(s) => b"10 M ",
                    STATE_DASH if changed(s) => b"[] 0 d ",
                    _ => continue,
                };
                parts.push(Part::Lit(default.to_vec()));
            }
            let op = bytes_of(item.stream, item.start, item.end)?;
            let kind = match &item.kind {
                RawKind::Text(t) => {
                    if t.font_name.is_empty() {
                        return Err(Error::Unsupported("the text run has no font".into()));
                    }
                    parts.push(Part::Lit(b"BT ".to_vec()));
                    parts.push(Part::Font {
                        key: key_of(item.stream)?,
                        name: t.font_name.to_vec(),
                        id: t.font_id,
                        size: t.size,
                    });
                    // Text state is part of the graphics state, so all of it is written:
                    // the end of the page may have left any of it changed.
                    let mut b = Vec::with_capacity(op.len() + 160);
                    put_nums(&mut b, &[t.tc]);
                    b.extend_from_slice(b"Tc ");
                    put_nums(&mut b, &[t.tw]);
                    b.extend_from_slice(b"Tw ");
                    put_nums(&mut b, &[t.th * 100.0]);
                    b.extend_from_slice(b"Tz ");
                    put_nums(&mut b, &[t.rise]);
                    b.extend_from_slice(b"Ts ");
                    b.extend_from_slice(format!("{} Tr ", t.render).as_bytes());
                    put_matrix_op(&mut b, &t.tm, "Tm");
                    put_show(&mut b, &op, t.show)?;
                    b.extend_from_slice(b" ET");
                    parts.push(Part::Lit(b));
                    0
                }
                RawKind::Image(_) => {
                    parts.push(Part::Src(key_of(item.stream)?, op));
                    1
                }
                RawKind::Path(_) => {
                    parts.push(Part::Src(key_of(item.stream)?, op));
                    2
                }
            };
            parts.push(Part::Lit(b" Q ".to_vec()));
            if tagged {
                parts.push(Part::Lit(b"EMC ".to_vec()));
            }
            plans.push(Plan {
                parts,
                pattern: item.base.then(&u),
                kind,
            });
        }
        Ok((plans, lifted, clipped))
    }

    /// Writes the copies with resource names of the target page, adding resources it
    /// lacks. Returns the bytes to append and the kind of each copy.
    fn build_copies(
        &mut self,
        step: &mut Step,
        source_page: ObjectId,
        target_id: ObjectId,
        end: &EndState,
        plans: Vec<Plan>,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let res = inherited(&self.pdf, target_id, b"Resources")
            .map(|o| resolve(&self.pdf, o))
            .and_then(as_dict)
            .cloned()
            .unwrap_or_default();
        let mut r = Resolver {
            source_page,
            res,
            changed: false,
            sources: HashMap::new(),
            names: HashMap::new(),
        };
        let mut out = b"\n".to_vec();
        // Close what the page left open, so the copies start from its outermost state.
        if end.in_text {
            out.extend_from_slice(b"ET ");
        }
        out.extend(b"EMC ".repeat(end.marked));
        out.extend(b"Q ".repeat(end.depth));
        let mut kinds = Vec::with_capacity(plans.len());
        for plan in plans {
            for part in plan.parts {
                match part {
                    Part::Lit(bytes) => out.extend_from_slice(&bytes),
                    Part::Src(key, bytes) => {
                        let mut at = 0usize;
                        for (cat, (a, b)) in resource_names(&bytes) {
                            let (a, b) = (a as usize, b as usize);
                            if a < at + 1 {
                                continue;
                            }
                            let name = decode_name(&bytes, (a as u32, b as u32));
                            let new = self.carry(step, &mut r, cat, key, &name, &plan.pattern);
                            if new != name {
                                out.extend_from_slice(&bytes[at..a - 1]);
                                put_name(&mut out, &new);
                                at = b;
                            }
                        }
                        out.extend_from_slice(&bytes[at..]);
                    }
                    Part::Font {
                        key,
                        name,
                        id,
                        size,
                    } => {
                        let new = match id {
                            Some(id) => self.place(&mut r, Cat::Font, &name, Object::Reference(id)),
                            None => self.carry(step, &mut r, Cat::Font, key, &name, &plan.pattern),
                        };
                        put_name(&mut out, &new);
                        out.push(b' ');
                        put_nums(&mut out, &[size]);
                        out.extend_from_slice(b"Tf ");
                    }
                    Part::ResetGs => {
                        let mut d = Dictionary::new();
                        d.set("Type", Object::Name(b"ExtGState".to_vec()));
                        for key in ["CA", "ca"] {
                            d.set(key, Object::Integer(1));
                        }
                        d.set("BM", Object::Name(b"Normal".to_vec()));
                        d.set("SMask", Object::Name(b"None".to_vec()));
                        for key in ["AIS", "OP", "op"] {
                            d.set(key, Object::Boolean(false));
                        }
                        d.set("TK", Object::Boolean(true));
                        d.set("OPM", Object::Integer(0));
                        let name =
                            self.place(&mut r, Cat::ExtGState, b"GSDefault", Object::Dictionary(d));
                        put_name(&mut out, &name);
                        out.extend_from_slice(b" gs ");
                    }
                }
            }
            kinds.push(plan.kind);
        }
        out.push(b'\n');
        if r.changed {
            self.record(step, target_id);
            let page = self
                .pdf
                .get_dictionary_mut(target_id)
                .map_err(|e| Error::Save(e.to_string()))?;
            page.set("Resources", Object::Dictionary(r.res));
        }
        Ok((out, kinds))
    }

    /// The resources a stream of the source page reads names from.
    fn source_resources(&self, page_id: ObjectId, key: StreamKey) -> Option<Dictionary> {
        let page = || {
            inherited(&self.pdf, page_id, b"Resources")
                .map(|o| resolve(&self.pdf, o))
                .and_then(as_dict)
                .cloned()
        };
        match key {
            StreamKey::Page => page(),
            StreamKey::Form(id) => match self.pdf.objects.get(&id) {
                Some(Object::Stream(s)) => get_dict(&self.pdf, &s.dict, b"Resources")
                    .cloned()
                    .or_else(page),
                _ => page(),
            },
        }
    }

    /// The name on the target page for resource `name` of the stream `key`.
    fn carry(
        &mut self,
        step: &mut Step,
        r: &mut Resolver,
        cat: Cat,
        key: StreamKey,
        name: &[u8],
        pattern: &Matrix,
    ) -> Vec<u8> {
        let bits = if cat == Cat::Pattern {
            pattern.0.map(f64::to_bits)
        } else {
            [0; 6]
        };
        let memo = (cat, key, name.to_vec(), bits);
        if let Some(done) = r.names.get(&memo) {
            return done.clone();
        }
        let lookup = |d: &Dictionary| {
            get_dict(&self.pdf, d, cat.key())
                .and_then(|c| c.get(name).ok())
                .cloned()
        };
        let source = r
            .sources
            .entry(key)
            .or_insert_with(|| self.source_resources(r.source_page, key))
            .clone();
        let found = source.as_ref().and_then(lookup).or_else(|| {
            (key != StreamKey::Page)
                .then(|| self.source_resources(r.source_page, StreamKey::Page))
                .flatten()
                .as_ref()
                .and_then(lookup)
        });
        let Some(mut value) = found else {
            return name.to_vec();
        };
        if cat == Cat::Pattern {
            value = self.rebased_pattern(step, value, pattern);
        }
        let new = self.place(r, cat, name, value);
        r.names.insert(memo, new.clone());
        new
    }

    /// A copy of a pattern whose matrix also applies `m`, or the pattern itself when `m`
    /// changes nothing.
    fn rebased_pattern(&mut self, step: &mut Step, value: Object, m: &Matrix) -> Object {
        if m.0
            .iter()
            .zip(Matrix::IDENTITY.0)
            .all(|(a, b)| (a - b).abs() < 1e-9)
        {
            return value;
        }
        let matrix = |d: &Dictionary| {
            let old = get_matrix(&self.pdf, d, b"Matrix").unwrap_or(Matrix::IDENTITY);
            Object::Array(
                old.then(m)
                    .0
                    .iter()
                    .map(|&v| Object::Real(v as f32))
                    .collect(),
            )
        };
        let copy = match resolve(&self.pdf, &value) {
            Object::Stream(s) => {
                let mut s = s.clone();
                let m = matrix(&s.dict);
                s.dict.set("Matrix", m);
                Object::Stream(s)
            }
            Object::Dictionary(d) => {
                let mut d = d.clone();
                let m = matrix(&d);
                d.set("Matrix", m);
                Object::Dictionary(d)
            }
            _ => return value,
        };
        Object::Reference(self.add_object(step, copy))
    }

    /// Finds or adds `value` in category `cat` of the target resources and returns its
    /// name there: `name` when free or already holding it, another name already holding
    /// it, or `name` with the first free numeric suffix.
    fn place(&self, r: &mut Resolver, cat: Cat, name: &[u8], value: Object) -> Vec<u8> {
        let mut dict = r
            .res
            .get(cat.key())
            .ok()
            .map(|o| resolve(&self.pdf, o))
            .and_then(as_dict)
            .cloned()
            .unwrap_or_default();
        if dict.get(name).ok() == Some(&value) {
            return name.to_vec();
        }
        if let Some((held, _)) = dict.iter().find(|(_, v)| **v == value) {
            return held.clone();
        }
        let mut fresh = name.to_vec();
        let mut n = 1u32;
        while dict.has(&fresh) {
            fresh = name.to_vec();
            fresh.extend_from_slice(format!("_{n}").as_bytes());
            n += 1;
        }
        dict.set(fresh.clone(), value);
        r.res.set(cat.key(), Object::Dictionary(dict));
        r.changed = true;
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures;
    use crate::model::{PageObject, TextRun};
    use crate::{ResizeOptions, TextOptions};

    fn objects(doc: &mut Document, page: u32) -> Vec<PageObject> {
        doc.page_objects(page).unwrap().objects.clone()
    }

    fn find(doc: &mut Document, page: u32, text: &str) -> PageObject {
        objects(doc, page)
            .into_iter()
            .find(|o| o.as_text().is_some_and(|t| t.text == text))
            .unwrap_or_else(|| panic!("no run {text:?}"))
    }

    fn by_id(doc: &mut Document, page: u32, id: ObjId) -> PageObject {
        objects(doc, page).into_iter().find(|o| o.id == id).unwrap()
    }

    fn content(doc: &Document, page: u32) -> Vec<u8> {
        doc.page_content(doc.page_id(page).unwrap())
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    /// Asserts that `copy` is `original` moved by `(dx, dy)`, glyph for glyph.
    fn same_look(original: &PageObject, copy: &PageObject, dx: f64, dy: f64) {
        let moved = |r: &Rect| Rect::new(r.x0 + dx, r.y0 + dy, r.x1 + dx, r.y1 + dy);
        let close = |a: &Rect, b: &Rect| {
            near(a.x0, b.x0) && near(a.y0, b.y0) && near(a.x1, b.x1) && near(a.y1, b.y1)
        };
        assert!(
            close(&moved(&original.bbox), &copy.bbox),
            "{:?} vs {:?}",
            original.bbox,
            copy.bbox
        );
        assert!(!copy.in_form);
        match (&original.kind, &copy.kind) {
            (crate::ObjectKind::Text(a), crate::ObjectKind::Text(b)) => {
                let strip = |t: &TextRun| {
                    (
                        t.text.clone(),
                        t.font.clone(),
                        t.size,
                        t.color,
                        t.invisible,
                        t.angle,
                    )
                };
                assert_eq!(strip(a), strip(b));
                assert_eq!(a.glyphs.len(), b.glyphs.len());
                for (g, h) in a.glyphs.iter().zip(&b.glyphs) {
                    assert!(close(&moved(&g.bbox), &h.bbox), "glyph {g:?} vs {h:?}");
                }
            }
            (a, b) => assert_eq!(a, b),
        }
    }

    #[test]
    fn copies_a_line_of_two_runs_as_one_step() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let (hello, world) = (find(&mut doc, 1, "Hello "), find(&mut doc, 1, "world"));
        let before = objects(&mut doc, 1);
        let next = before.iter().map(|o| o.id).max().unwrap() + 1;
        let done = doc
            .duplicate(1, &[hello.id, world.id], 1, 10.0, -400.0)
            .unwrap();
        assert_eq!(done.ids, [next, next + 1]);
        assert!(!done.lifted && !done.clipped);
        assert_eq!(doc.history(), ["duplicate"]);
        let after = objects(&mut doc, 1);
        // Everything that was there is unchanged, ids included; the copies come last.
        assert_eq!(after[..before.len()], before[..]);
        same_look(&hello, &after[before.len()], 10.0, -400.0);
        same_look(&world, &after[before.len() + 1], 10.0, -400.0);
        // The copied line reads as a line of its own, made of the two copies.
        let layout = doc.page_layout(1).unwrap();
        let lines: Vec<_> = layout.blocks.iter().flat_map(|b| &b.lines).collect();
        let copy = lines.iter().find(|l| l.runs == done.ids).unwrap();
        assert_eq!(copy.text, "Hello world");
        assert!(lines.iter().any(|l| l.runs == [hello.id, world.id]));
        // The copy survives a save and reload with the same look.
        let mut again = Document::from_bytes(&doc.save().unwrap()).unwrap();
        let reloaded = objects(&mut again, 1);
        assert_eq!(reloaded.len(), after.len());
        same_look(&hello, &reloaded[before.len()], 10.0, -400.0);
        same_look(&world, &reloaded[before.len() + 1], 10.0, -400.0);
    }

    #[test]
    fn copies_an_image_and_a_path_with_their_state() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let all = objects(&mut doc, 1);
        let image = all.iter().find(|o| o.as_image().is_some()).unwrap().clone();
        let path = all.iter().find(|o| o.as_path().is_some()).unwrap().clone();
        let fonts_before = doc.pdf.objects.len();
        let done = doc
            .duplicate(1, &[image.id, path.id], 1, -50.0, -300.5)
            .unwrap();
        same_look(&image, &by_id(&mut doc, 1, done.ids[0]), -50.0, -300.5);
        same_look(&path, &by_id(&mut doc, 1, done.ids[1]), -50.0, -300.5);
        // Resources are reused, not re-embedded: one new object, the content stream.
        assert_eq!(doc.pdf.objects.len(), fonts_before + 1);
        let bytes = String::from_utf8_lossy(&content(&doc, 1)).into_owned();
        let tail = &bytes[bytes.rfind("/Im1 Do").unwrap()..];
        for state in ["2 w", "[3 1] 0 d", "0 0.5 0 RG", "/GS1 gs"] {
            assert!(tail.contains(state), "{state} missing in {tail}");
        }
    }

    #[test]
    fn copies_form_text_into_the_page_without_touching_the_form() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let original = find(&mut doc, 1, "In a form");
        assert!(original.in_form);
        let form_id = doc
            .pdf
            .objects
            .iter()
            .find(|(_, o)| matches!(o, Object::Stream(s) if s.dict.has(b"BBox")))
            .map(|(id, _)| *id)
            .unwrap();
        let form = doc.pdf.objects[&form_id].clone();
        let done = doc.duplicate(1, &[original.id], 1, 0.0, -500.0).unwrap();
        let copy = by_id(&mut doc, 1, done.ids[0]);
        same_look(&original, &copy, 0.0, -500.0);
        assert_eq!(copy.as_text().unwrap().font, "Courier");
        assert_eq!(doc.pdf.objects[&form_id], form);
        // The page's own F1 is Helvetica, so the form's Courier joins under a new name.
        let tail = content(&doc, 1);
        assert!(String::from_utf8_lossy(&tail).contains("/F1_1 10 Tf"));
        assert_eq!(
            find(&mut doc, 1, "Hello ").as_text().unwrap().font,
            "Helvetica"
        );
        // Moving 500pt down leaves the form's bounding box: the copy was lifted out.
        assert!(done.lifted && !done.clipped);
    }

    #[test]
    fn keeps_the_cut_of_a_clip_and_leaves_clips_that_do_not_cut() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let cropped = find(&mut doc, 1, "Cropped");
        let done = doc.duplicate(1, &[cropped.id], 1, 100.0, -200.0).unwrap();
        assert!(done.clipped && !done.lifted);
        // The clip is painted again, moved with the copy, so the same letters show.
        let bytes = String::from_utf8_lossy(&content(&doc, 1)).into_owned();
        let tail = &bytes[bytes.rfind("Cropped").unwrap() - 300..];
        assert!(tail.contains("60 520 30 20 re W n"), "{tail}");
        let state = doc.state(1).unwrap();
        let index = state
            .objects
            .objects
            .iter()
            .position(|o| o.id == done.ids[0])
            .unwrap();
        let clip = state.interp.items[index].clip.as_ref().unwrap();
        assert!(
            near(clip.rect.x0, 160.0) && near(clip.rect.y1, 340.0),
            "{:?}",
            clip.rect
        );

        // A run its clip group does not cut is copied out of the group.
        let mut doc = Document::from_bytes(&fixtures::clipped()).unwrap();
        let run = find(&mut doc, 1, "Clipped");
        let done = doc.duplicate(1, &[run.id], 1, 0.0, -100.0).unwrap();
        assert!(done.lifted && !done.clipped);
        let copy = by_id(&mut doc, 1, done.ids[0]);
        same_look(&run, &copy, 0.0, -100.0);
        let state = doc.state(1).unwrap();
        assert!(state.interp.items.last().unwrap().clip.is_none());
        // Inside the clip, nothing is left behind.
        let done = doc.duplicate(1, &[run.id], 1, 2.0, 1.0).unwrap();
        assert!(!done.lifted && !done.clipped);
    }

    #[test]
    fn moves_a_pattern_with_its_copy() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let shaded = objects(&mut doc, 1)
            .into_iter()
            .filter(|o| o.as_path().is_some())
            .next_back()
            .unwrap();
        doc.duplicate(1, &[shaded.id], 1, 0.0, -300.0).unwrap();
        let page = doc.pdf.get_dictionary(doc.page_id(1).unwrap()).unwrap();
        let patterns = get_dict(&doc.pdf, page, b"Resources")
            .and_then(|r| get_dict(&doc.pdf, r, b"Pattern"))
            .unwrap();
        let copy = resolve(&doc.pdf, patterns.get(b"P1_1").unwrap());
        let m = get_matrix(&doc.pdf, as_dict(copy).unwrap(), b"Matrix").unwrap();
        assert_eq!(m, Matrix::translate(0.0, -300.0));
        assert!(String::from_utf8_lossy(&content(&doc, 1)).contains("/P1_1 scn"));
    }

    #[test]
    fn starts_from_clean_state_where_the_page_leaves_it_changed() {
        let mut doc = Document::from_bytes(&fixtures::unbalanced()).unwrap();
        let black = find(&mut doc, 1, "Black");
        let shifted = find(&mut doc, 1, "Shifted");
        let done = doc
            .duplicate(1, &[black.id, shifted.id], 1, 0.0, -200.0)
            .unwrap();
        same_look(&black, &by_id(&mut doc, 1, done.ids[0]), 0.0, -200.0);
        same_look(&shifted, &by_id(&mut doc, 1, done.ids[1]), 0.0, -200.0);
        let bytes = String::from_utf8_lossy(&content(&doc, 1)).into_owned();
        let tail = &bytes[bytes.find("Shifted) Tj ET").unwrap()..];
        for reset in ["Q ", "/GSDefault gs", "0 g", "1 w", "0 Tc"] {
            assert!(tail.contains(reset), "{reset} missing in {tail}");
        }
        // A second copy finds the page balanced and the reset state already named.
        let again = doc.duplicate(1, &[black.id], 1, 0.0, -300.0).unwrap();
        same_look(&black, &by_id(&mut doc, 1, again.ids[0]), 0.0, -300.0);
        let resources = doc.pdf.get_dictionary(doc.page_id(1).unwrap()).unwrap();
        let states = get_dict(&doc.pdf, resources, b"Resources")
            .and_then(|r| get_dict(&doc.pdf, r, b"ExtGState"))
            .unwrap();
        assert_eq!(states.len(), 2);
    }

    #[test]
    fn pastes_onto_another_page_with_its_own_resources() {
        let mut doc = Document::from_bytes(&fixtures::two_pages()).unwrap();
        let source = find(&mut doc, 1, "From page one");
        let resident = find(&mut doc, 2, "On page two");
        let done = doc.duplicate(1, &[source.id], 2, 0.0, -100.0).unwrap();
        assert_eq!(done.ids, [resident.id + 1]);
        let copy = by_id(&mut doc, 2, done.ids[0]);
        same_look(&source, &copy, 0.0, -100.0);
        assert_eq!(find(&mut doc, 2, "On page two"), resident);
        assert_eq!(objects(&mut doc, 1), std::slice::from_ref(&source));
        let mut again = Document::from_bytes(&doc.save().unwrap()).unwrap();
        same_look(&source, &objects(&mut again, 2)[1], 0.0, -100.0);
        assert_eq!(objects(&mut again, 2)[0].as_text().unwrap().font, "Courier");
    }

    #[test]
    fn ids_are_reproducible_when_edits_are_replayed() {
        let replay = || {
            let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
            let all: Vec<ObjId> = objects(&mut doc, 1).iter().map(|o| o.id).collect();
            let first = doc.duplicate(1, &[all[0], all[1]], 1, 5.0, -400.0).unwrap();
            doc.translate(1, first.ids[1], 3.0, 0.0).unwrap();
            let second = doc
                .duplicate(1, &[first.ids[0], all[3]], 1, 0.0, -50.0)
                .unwrap();
            doc.delete(1, all[2]).unwrap();
            (first, second, objects(&mut doc, 1))
        };
        let (a, b) = (replay(), replay());
        assert_eq!(a, b);
        let (first, second, _) = a;
        assert_eq!(second.ids, [first.ids[1] + 1, first.ids[1] + 2]);
    }

    #[test]
    fn undo_restores_the_page_bytes() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let page_id = doc.page_id(1).unwrap();
        let (bytes, dict) = (content(&doc, 1), doc.pdf.objects[&page_id].clone());
        let before = objects(&mut doc, 1);
        let ids: Vec<ObjId> = before.iter().map(|o| o.id).collect();
        let done = doc.duplicate(1, &ids, 1, 3.0, -400.0).unwrap();
        assert_eq!(done.ids.len(), ids.len());
        assert_ne!(content(&doc, 1), bytes);
        assert_eq!(doc.undo(), Some(1));
        assert_eq!(content(&doc, 1), bytes);
        assert_eq!(doc.pdf.objects[&page_id], dict);
        assert_eq!(objects(&mut doc, 1), before);
        assert_eq!(doc.redo(), Some(1));
        assert_eq!(objects(&mut doc, 1).len(), 2 * before.len());
    }

    #[test]
    fn a_failed_duplicate_changes_nothing() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let before = objects(&mut doc, 1);
        let bytes = content(&doc, 1);
        let good = before[0].id;
        assert!(matches!(
            doc.duplicate(1, &[good, 999], 1, 1.0, 1.0),
            Err(Error::NoSuchObject { id: 999, .. })
        ));
        assert!(matches!(
            doc.duplicate(1, &[good], 1, f64::NAN, 1.0),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            doc.duplicate(1, &[], 1, 1.0, 1.0),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            doc.duplicate(1, &[good], 7, 1.0, 1.0),
            Err(Error::NoSuchPage(7))
        ));
        assert_eq!(content(&doc, 1), bytes);
        assert_eq!(objects(&mut doc, 1), before);
        assert!(doc.history().is_empty());
        // The next copy still gets the next id.
        let next = before.iter().map(|o| o.id).max().unwrap() + 1;
        assert_eq!(doc.duplicate(1, &[good], 1, 0.0, -1.0).unwrap().ids, [next]);
    }

    #[test]
    fn other_edits_work_on_the_copies() {
        let mut doc = Document::from_bytes(&fixtures::copy_sources()).unwrap();
        let (hello, world) = (find(&mut doc, 1, "Hello "), find(&mut doc, 1, "world"));
        let image = objects(&mut doc, 1)
            .into_iter()
            .find(|o| o.as_image().is_some())
            .unwrap();
        let done = doc
            .duplicate(1, &[hello.id, world.id, image.id], 1, 0.0, -400.0)
            .unwrap();
        let [h, w, im] = done.ids[..] else { panic!() };
        doc.translate(1, h, 20.0, 0.0).unwrap();
        doc.translate(1, w, 20.0, 0.0).unwrap();
        same_look(&hello, &by_id(&mut doc, 1, h), 20.0, -400.0);
        let target = Rect::new(50.0, 50.0, 90.0, 70.0);
        doc.fit(1, im, target).unwrap();
        assert!(near(by_id(&mut doc, 1, im).bbox.x1, 90.0));
        doc.resize_object(
            1,
            im,
            20.0,
            10.0,
            Default::default(),
            &ResizeOptions::default(),
        )
        .unwrap();
        assert!(near(by_id(&mut doc, 1, im).bbox.width(), 20.0));
        doc.replace_line(1, h, "Goodbye world", &TextOptions::default())
            .unwrap();
        let layout = doc.page_layout(1).unwrap();
        let texts: Vec<_> = layout
            .blocks
            .iter()
            .flat_map(|b| b.lines.iter().map(|l| l.text.clone()))
            .collect();
        assert!(texts.contains(&"Goodbye world".to_string()), "{texts:?}");
        assert!(texts.contains(&"Hello world".to_string()), "{texts:?}");
        doc.delete(1, im).unwrap();
        assert!(!objects(&mut doc, 1).iter().any(|o| o.id == im));
        while doc.undo().is_some() {}
        assert_eq!(objects(&mut doc, 1).len(), 7);
    }

    #[test]
    fn marks_copies_as_artifacts_in_a_tagged_pdf() {
        let mut pdf = lopdf::Document::load_mem(&fixtures::copy_sources()).unwrap();
        let root = pdf.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let mut mark = Dictionary::new();
        mark.set("Marked", Object::Boolean(true));
        pdf.get_dictionary_mut(root)
            .unwrap()
            .set("MarkInfo", Object::Dictionary(mark));
        let mut tagged = Vec::new();
        pdf.save_to(&mut tagged).unwrap();
        let mut doc = Document::from_bytes(&tagged).unwrap();
        let hello = find(&mut doc, 1, "Hello ");
        doc.duplicate(1, &[hello.id], 1, 0.0, -400.0).unwrap();
        let bytes = String::from_utf8_lossy(&content(&doc, 1)).into_owned();
        let tail = &bytes[bytes.rfind("/Artifact BMC").unwrap()..];
        assert!(tail.contains("(Hello ) Tj ET Q EMC"), "{tail}");
        let untagged = String::from_utf8_lossy(&fixtures::copy_sources()).into_owned();
        assert!(!untagged.contains("Artifact"));
    }
}
