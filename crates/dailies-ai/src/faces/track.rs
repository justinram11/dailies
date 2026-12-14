//! Linking per-frame detections into face tracks within a clip (P6-T1), and summarising a
//! track (time range, embedding, quality, "not a live person" flags). Pure: the `faces`
//! stage feeds it detections in frame order.
//!
//! Each sampled frame's detections are matched to the open tracks greedily by affinity:
//! box overlap, centre distance in face widths and, when both have one, the embedding
//! cosine (two people crossing don't swap tracks). A track stays open for `max_gap_s`
//! without a detection; afterwards, tracks of the same face separated by a short gap
//! (looked away, occluded) are stitched by embedding. Mouth activity and texture change
//! are measured between consecutive aligned crops of a track.

use crate::faces::model::{Quality, iou, mouth_activity, texture_change};
use crate::sherpa::cosine;

/// One face in one sampled frame, in proxy pixels.
#[derive(Debug, Clone)]
pub struct Detection {
    pub t: f64,
    pub frame: u64,
    /// x0, y0, x1, y1.
    pub bbox: [f32; 4],
    pub kps: [[f32; 2]; 5],
    pub score: f32,
    pub quality: Quality,
    /// ArcFace embedding (faces at least `min_face_px` wide).
    pub emb: Option<Vec<f32>>,
    /// Aligned crop luma, kept only until the next detection of the track.
    pub crop: Option<Vec<u8>>,
    /// Inside a screen / picture-frame rectangle.
    pub screen: bool,
    /// [`crate::faces::model::landmark_shape`].
    pub shape: [f32; 6],
    /// Mouth activity and texture change since the track's previous sample.
    pub mouth: Option<f32>,
    pub texture: Option<f32>,
}

impl Detection {
    pub fn width(&self) -> f32 {
        self.bbox[2] - self.bbox[0]
    }
    fn centre(&self) -> [f32; 2] {
        [
            (self.bbox[0] + self.bbox[2]) / 2.0,
            (self.bbox[1] + self.bbox[3]) / 2.0,
        ]
    }
}

#[derive(Debug, Clone)]
pub struct TrackParams {
    /// A track without a detection for this long is closed.
    pub max_gap_s: f64,
    /// Closed tracks this close in time with similar embeddings are stitched.
    pub stitch_gap_s: f64,
    pub stitch_similarity: f32,
    /// Two detections whose embeddings are less similar than this are never linked.
    pub min_link_similarity: f32,
    /// Mouth/texture change is only measured between samples at most this far apart.
    pub max_pair_s: f64,
}

impl Default for TrackParams {
    fn default() -> Self {
        Self {
            max_gap_s: 1.2,
            stitch_gap_s: 3.0,
            stitch_similarity: 0.5,
            min_link_similarity: 0.2,
            max_pair_s: 0.8,
        }
    }
}

#[derive(Debug, Default)]
struct Open {
    dets: Vec<Detection>,
    last_emb: Option<Vec<f32>>,
    /// When the track last got an embedding, and the best quality embedded so far.
    last_emb_t: f64,
    best_q: f32,
}

/// A track that got an embedding this recently doesn't need another one, unless the new
/// face is clearly better.
pub const EMBED_EVERY_S: f64 = 1.0;
const EMBED_BETTER: f32 = 1.25;

/// Incremental tracker: [`Tracker::push`] each sampled frame in order, then
/// [`Tracker::finish`].
#[derive(Debug, Default)]
pub struct Tracker {
    p: TrackParams,
    open: Vec<Open>,
    closed: Vec<Vec<Detection>>,
}

impl Tracker {
    pub fn new(p: TrackParams) -> Self {
        Self {
            p,
            ..Default::default()
        }
    }

    /// Which of a frame's detections are worth embedding: those that don't clearly
    /// continue an open track embedded within [`EMBED_EVERY_S`] (or are clearly better than
    /// its best face). Embeddings dominate the cost; one per track per second is plenty
    /// for tracking, clustering and the quality-weighted mean.
    pub fn wants_embedding(&self, t: f64, dets: &[Detection]) -> Vec<bool> {
        let mut claims: Vec<Option<usize>> = vec![None; dets.len()];
        for (j, d) in dets.iter().enumerate() {
            let mut best: Option<(f32, usize)> = None;
            for (k, o) in self.open.iter().enumerate() {
                let last = o.dets.last().expect("non-empty");
                if t - last.t > self.p.max_gap_s {
                    continue;
                }
                let v = iou(&last.bbox, &d.bbox);
                if v >= 0.3 && best.is_none_or(|b| v > b.0) {
                    best = Some((v, k));
                }
            }
            claims[j] = best.map(|b| b.1);
        }
        dets.iter()
            .enumerate()
            .map(|(j, d)| {
                let Some(k) = claims[j] else { return true };
                // Two faces near one track: let the embeddings decide.
                if claims.iter().filter(|c| **c == Some(k)).count() > 1 {
                    return true;
                }
                let o = &self.open[k];
                o.last_emb.is_none()
                    || t - o.last_emb_t >= EMBED_EVERY_S
                    || d.quality.quality > o.best_q * EMBED_BETTER
            })
            .collect()
    }

    pub fn push(&mut self, t: f64, dets: Vec<Detection>) {
        // Close tracks that have been gone too long.
        let gap = self.p.max_gap_s;
        let (keep, gone): (Vec<Open>, Vec<Open>) = std::mem::take(&mut self.open)
            .into_iter()
            .partition(|o| t - o.dets.last().map_or(f64::MIN, |d| d.t) <= gap);
        self.open = keep;
        for g in gone {
            self.close(g);
        }
        let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
        for (k, o) in self.open.iter().enumerate() {
            let last = o.dets.last().expect("open tracks have detections");
            for (j, d) in dets.iter().enumerate() {
                if let Some(a) = affinity(last, o.last_emb.as_deref(), d, &self.p) {
                    pairs.push((a, k, j));
                }
            }
        }
        pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let mut track_of: Vec<Option<usize>> = vec![None; dets.len()];
        let mut used = vec![false; self.open.len()];
        for (_, k, j) in pairs {
            if track_of[j].is_none() && !used[k] {
                track_of[j] = Some(k);
                used[k] = true;
            }
        }
        for (j, mut d) in dets.into_iter().enumerate() {
            match track_of[j] {
                Some(k) => {
                    let o = &mut self.open[k];
                    let last = o.dets.last_mut().expect("non-empty");
                    if d.t - last.t <= self.p.max_pair_s
                        && let (Some(a), Some(b)) = (&last.crop, &d.crop)
                    {
                        d.mouth = Some(mouth_activity(a, b));
                        d.texture = Some(texture_change(a, b));
                    }
                    last.crop = None;
                    if let Some(e) = &d.emb {
                        o.last_emb = Some(e.clone());
                        o.last_emb_t = d.t;
                        o.best_q = o.best_q.max(d.quality.quality);
                    }
                    o.dets.push(d);
                }
                None => self.open.push(Open {
                    last_emb: d.emb.clone(),
                    last_emb_t: d.t,
                    best_q: if d.emb.is_some() {
                        d.quality.quality
                    } else {
                        0.0
                    },
                    dets: vec![d],
                }),
            }
        }
    }

    fn close(&mut self, mut o: Open) {
        for d in &mut o.dets {
            d.crop = None;
        }
        self.closed.push(o.dets);
    }

    /// Close everything, stitch fragments of the same face, drop one-off false positives.
    pub fn finish(mut self) -> Vec<Vec<Detection>> {
        for o in std::mem::take(&mut self.open) {
            self.close(o);
        }
        let mut tracks = self.closed;
        tracks.sort_by(|a, b| a[0].t.total_cmp(&b[0].t));
        let tracks = stitch(tracks, &self.p);
        tracks
            .into_iter()
            .filter(|t| t.len() >= 2 || t[0].score >= 0.7)
            .collect()
    }
}

fn affinity(
    last: &Detection,
    last_emb: Option<&[f32]>,
    d: &Detection,
    p: &TrackParams,
) -> Option<f32> {
    if d.t <= last.t || d.t - last.t > p.max_gap_s {
        return None;
    }
    let (wa, wb) = (last.width().max(1.0), d.width().max(1.0));
    let ratio = wb / wa;
    if !(0.6..=1.67).contains(&ratio) {
        return None;
    }
    let o = iou(&last.bbox, &d.bbox);
    let (ca, cb) = (last.centre(), d.centre());
    // In face widths, but a small face far away moves as many pixels as a big one when
    // the camera pans, so the unit never drops below 48 px.
    let unit = ((wa + wb) / 2.0).max(48.0);
    let cd = ((ca[0] - cb[0]).powi(2) + (ca[1] - cb[1]).powi(2)).sqrt() / unit;
    // Faster motion is allowed across a longer gap.
    let reach = 0.9 + 0.6 * (d.t - last.t) as f32;
    if o < 0.15 && cd > reach {
        return None;
    }
    let mut a = o + 0.5 * (1.0 - (cd / reach).min(1.0));
    if let (Some(x), Some(y)) = (last_emb, d.emb.as_deref()) {
        let c = cosine(x, y);
        if c < p.min_link_similarity {
            return None;
        }
        a += 0.5 * c;
    }
    Some(a)
}

/// Quality-weighted mean embedding of a track's embedded detections.
pub fn mean_embedding(dets: &[Detection]) -> Option<Vec<f32>> {
    let mut sum: Option<Vec<f32>> = None;
    for d in dets {
        let Some(e) = &d.emb else { continue };
        let w = d.quality.quality.max(0.02);
        match &mut sum {
            None => sum = Some(e.iter().map(|x| x * w).collect()),
            Some(s) if s.len() == e.len() => {
                for (a, x) in s.iter_mut().zip(e) {
                    *a += x * w;
                }
            }
            Some(_) => {}
        }
    }
    sum.map(crate::llm::normalize)
}

fn stitch(tracks: Vec<Vec<Detection>>, p: &TrackParams) -> Vec<Vec<Detection>> {
    let means: Vec<Option<Vec<f32>>> = tracks.iter().map(|t| mean_embedding(t)).collect();
    let n = tracks.len();
    // next[i] = the track i continues into.
    let mut next: Vec<Option<usize>> = vec![None; n];
    let mut has_prev = vec![false; n];
    for i in 0..n {
        let end = tracks[i].last().unwrap().t;
        let Some(ei) = &means[i] else { continue };
        let mut best: Option<(f32, usize)> = None;
        for j in 0..n {
            if j == i || has_prev[j] {
                continue;
            }
            let start = tracks[j][0].t;
            if start <= end || start - end > p.stitch_gap_s {
                continue;
            }
            let Some(ej) = &means[j] else { continue };
            // Another face visible across the gap that is closer in time doesn't matter;
            // only the embedding decides.
            let c = cosine(ei, ej);
            if c >= p.stitch_similarity && best.is_none_or(|b| c > b.0) {
                best = Some((c, j));
            }
        }
        if let Some((_, j)) = best {
            next[i] = Some(j);
            has_prev[j] = true;
        }
    }
    let mut taken = vec![false; n];
    let mut tracks: Vec<Option<Vec<Detection>>> = tracks.into_iter().map(Some).collect();
    let mut out = Vec::new();
    for i in 0..n {
        if has_prev[i] || taken[i] {
            continue;
        }
        let mut chain = Vec::new();
        let mut k = Some(i);
        while let Some(x) = k {
            if taken[x] {
                break;
            }
            taken[x] = true;
            chain.extend(tracks[x].take().unwrap_or_default());
            k = next[x];
        }
        out.push(chain);
    }
    out
}

/// What is stored for a track.
#[derive(Debug, Clone)]
pub struct TrackSummary {
    pub t0: f64,
    pub t1: f64,
    pub detections: usize,
    pub embedded: usize,
    pub max_w: f32,
    pub small: bool,
    pub quality: f32,
    pub embedding: Option<Vec<f32>>,
    pub suspect: Option<&'static str>,
    pub motion: Option<f32>,
    pub mouth: Option<f32>,
    /// Index of the cover detection.
    pub best: usize,
}

fn median(mut v: Vec<f32>) -> Option<f32> {
    if v.is_empty() {
        return None;
    }
    v.sort_by(f32::total_cmp);
    Some(v[v.len() / 2])
}

/// Summarise a track sampled at `fps` (its time range covers half a sample interval on
/// each side of its first and last detection).
pub fn summarise(dets: &[Detection], fps: f64, min_face_px: f32) -> TrackSummary {
    let half = 0.5 / fps.max(0.1);
    let max_w = dets.iter().map(|d| d.width()).fold(0.0, f32::max);
    let embedded: Vec<&Detection> = dets.iter().filter(|d| d.emb.is_some()).collect();
    let mut qs: Vec<f32> = if embedded.is_empty() {
        dets.iter().map(|d| d.quality.quality).collect()
    } else {
        embedded.iter().map(|d| d.quality.quality).collect()
    };
    qs.sort_by(|a, b| b.total_cmp(a));
    let top = qs.iter().take(3).copied().collect::<Vec<_>>();
    let quality = top.iter().sum::<f32>() / top.len().max(1) as f32;
    let best = (0..dets.len())
        .max_by(|&a, &b| {
            let key = |d: &Detection| (d.emb.is_some(), d.quality.quality);
            let (ka, kb) = (key(&dets[a]), key(&dets[b]));
            ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1)).then(b.cmp(&a))
        })
        .unwrap_or(0);
    let textures: Vec<f32> = dets.iter().filter_map(|d| d.texture).collect();
    let mouths: Vec<f32> = dets.iter().filter_map(|d| d.mouth).collect();
    let motion = median(textures.clone());
    let span = dets.last().map_or(0.0, |d| d.t) - dets.first().map_or(0.0, |d| d.t);
    // Static: a face whose landmark shape and texture never change (a photo or a poster
    // moving rigidly with the camera, or nothing moving at all).
    // Measured on every detection big enough to align (not only the embedded ones).
    let sized: Vec<&Detection> = dets.iter().filter(|d| d.width() >= min_face_px).collect();
    let shape_std = {
        let n = sized.len() as f32;
        if n < 2.0 {
            f32::MAX
        } else {
            let mut acc = 0.0;
            for k in 0..6 {
                let m = sized.iter().map(|d| d.shape[k]).sum::<f32>() / n;
                let v = sized.iter().map(|d| (d.shape[k] - m).powi(2)).sum::<f32>() / n;
                acc += v.sqrt();
            }
            acc / 6.0
        }
    };
    let screens = dets.iter().filter(|d| d.screen).count();
    let suspect = if dets.len() >= 2 && screens * 2 >= dets.len() {
        Some("screen")
    } else if sized.len() >= 6
        && span >= 3.0
        && shape_std < STATIC_SHAPE
        && textures.len() >= 4
        && motion.is_some_and(|m| m < STATIC_TEXTURE)
    {
        Some("static")
    } else {
        None
    };
    TrackSummary {
        t0: (dets[0].t - half).max(0.0),
        t1: dets.last().unwrap().t + half,
        detections: dets.len(),
        embedded: embedded.len(),
        max_w,
        small: max_w < min_face_px,
        quality,
        embedding: mean_embedding(dets),
        suspect,
        motion,
        mouth: (!mouths.is_empty()).then(|| mouths.iter().sum::<f32>() / mouths.len() as f32),
        best,
    }
}

/// A live face's landmark shape varies more than this (std in eye distances). Measured: a
/// still photo moved across the frame 0.010–0.015 (0.0004 when the camera is still); live
/// children on the fixture card change far more.
pub const STATIC_SHAPE: f32 = 0.02;
/// Median luma change of the aligned face between samples below which nothing moves.
/// Measured: a still photo moved across the frame 2.9–3.4 (H.264 and resampling noise),
/// live faces on the fixture card 6.8–34 at 2–3 samples a second.
pub const STATIC_TEXTURE: f32 = 3.5;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faces::model::{ARC_TEMPLATE, landmark_shape, quality};

    fn det(t: f64, x: f32, w: f32, emb: Option<Vec<f32>>) -> Detection {
        let bbox = [x, 100.0, x + w, 100.0 + w * 1.2];
        let s = w / 112.0;
        let kps = ARC_TEMPLATE.map(|p| [x + p[0] * s, 100.0 + p[1] * s]);
        Detection {
            t,
            frame: (t * 30.0) as u64,
            bbox,
            kps,
            score: 0.8,
            quality: quality(w, &kps, 0.8, None),
            emb,
            crop: None,
            screen: false,
            shape: landmark_shape(&kps),
            mouth: None,
            texture: None,
        }
    }

    fn e(a: f32) -> Vec<f32> {
        crate::llm::normalize(vec![a.cos(), a.sin(), 0.1])
    }

    #[test]
    fn a_walk_across_the_frame_is_one_track() {
        let mut tr = Tracker::new(TrackParams::default());
        // 3 fps, the face moves 40 px per sample (a brisk walk at 1080p), 10 s.
        for k in 0..30 {
            let t = k as f64 / 3.0;
            tr.push(t, vec![det(t, 100.0 + 40.0 * k as f32, 80.0, Some(e(0.0)))]);
        }
        let t = tr.finish();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].len(), 30);
    }

    #[test]
    fn two_people_crossing_keep_their_tracks() {
        let mut tr = Tracker::new(TrackParams::default());
        for k in 0..12 {
            let t = k as f64 / 3.0;
            let xa = 100.0 + 50.0 * k as f32;
            let xb = 650.0 - 50.0 * k as f32;
            tr.push(
                t,
                vec![
                    det(t, xa, 80.0, Some(e(0.0))),
                    det(t, xb, 80.0, Some(e(1.5))),
                ],
            );
        }
        let t = tr.finish();
        assert_eq!(
            t.len(),
            2,
            "{:?}",
            t.iter().map(|x| x.len()).collect::<Vec<_>>()
        );
        for track in &t {
            let first = track[0].emb.clone().unwrap();
            assert!(
                track
                    .iter()
                    .all(|d| cosine(d.emb.as_ref().unwrap(), &first) > 0.99)
            );
        }
    }

    #[test]
    fn a_short_occlusion_is_stitched() {
        let mut tr = Tracker::new(TrackParams::default());
        for k in 0..20 {
            let t = k as f64 / 3.0;
            // Gone for 2 s in the middle, and back somewhere else.
            let d = if (6..12).contains(&k) {
                vec![]
            } else if k < 6 {
                vec![det(t, 100.0, 80.0, Some(e(0.0)))]
            } else {
                vec![det(t, 600.0, 80.0, Some(e(0.05)))]
            };
            tr.push(t, d);
        }
        let t = tr.finish();
        assert_eq!(t.len(), 1);
        let s = summarise(&t[0], 3.0, 32.0);
        assert!(s.t0 < 0.01 && s.t1 > 6.0);
    }

    #[test]
    fn a_still_photo_is_suspect_and_small_faces_are_small() {
        let mut dets: Vec<Detection> = (0..12)
            .map(|k| {
                let mut d = det(k as f64 / 3.0, 100.0 + 5.0 * k as f32, 80.0, Some(e(0.0)));
                d.texture = Some(0.8);
                d
            })
            .collect();
        let s = summarise(&dets, 3.0, 32.0);
        assert_eq!(s.suspect, Some("static"));
        // The same with a face that moves.
        for (k, d) in dets.iter_mut().enumerate() {
            d.shape[0] += 0.05 * (k % 3) as f32;
            d.texture = Some(6.0);
        }
        assert_eq!(summarise(&dets, 3.0, 32.0).suspect, None);
        let tiny: Vec<Detection> = (0..4).map(|k| det(k as f64, 10.0, 20.0, None)).collect();
        let s = summarise(&tiny, 3.0, 32.0);
        assert!(s.small && s.embedding.is_none());
        let mut tv = tiny.clone();
        for d in &mut tv {
            d.screen = true;
        }
        assert_eq!(summarise(&tv, 3.0, 32.0).suspect, Some("screen"));
    }
}
