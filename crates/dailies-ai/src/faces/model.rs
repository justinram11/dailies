//! Face models on ONNX Runtime (CPU, D23): SCRFD for detection and ArcFace for embeddings,
//! from InsightFace's buffalo_l pack. **The weights are for non-commercial research use
//! only** (fine for a personal library; replace them before distributing Dailies). Both
//! sit behind [`FaceDetector`] / [`FaceEmbedder`] so another detector or recogniser can be
//! swapped in (the model id goes into the stage version and the cluster tables).
//!
//! Also the pure image maths the stage needs: the similarity transform that aligns five
//! landmarks onto ArcFace's 112×112 template, bilinear warping, and per-face quality
//! (size, sharpness, pose, occluded eyes), mouth activity and texture change between two
//! aligned crops.

use std::path::Path;
use std::sync::Mutex;

use anyhow::Context;

use crate::embed::init_ort;
use crate::llm::normalize;

/// ArcFace's landmark template for a 112×112 crop (left eye, right eye, nose, left and
/// right mouth corner).
pub const ARC_TEMPLATE: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];
pub const CROP: usize = 112;

/// A detected face in the coordinates of the image given to the detector.
#[derive(Debug, Clone, PartialEq)]
pub struct RawFace {
    /// x0, y0, x1, y1.
    pub bbox: [f32; 4],
    pub kps: [[f32; 2]; 5],
    pub score: f32,
}

impl RawFace {
    pub fn width(&self) -> f32 {
        self.bbox[2] - self.bbox[0]
    }
    pub fn scaled(&self, s: f32) -> RawFace {
        RawFace {
            bbox: self.bbox.map(|v| v * s),
            kps: self.kps.map(|p| [p[0] * s, p[1] * s]),
            score: self.score,
        }
    }
}

/// Finds faces in an RGB24 image.
pub trait FaceDetector: Send + Sync {
    fn model_id(&self) -> &str;
    /// `rgb` is `w × h` RGB24; `w` and `h` are multiples of 32.
    fn detect(
        &self,
        rgb: &[u8],
        w: usize,
        h: usize,
        min_score: f32,
    ) -> anyhow::Result<Vec<RawFace>>;
}

/// Embeds aligned 112×112 RGB24 crops into L2-normalised vectors.
pub trait FaceEmbedder: Send + Sync {
    fn model_id(&self) -> &str;
    fn embed(&self, crops: &[Vec<u8>]) -> anyhow::Result<Vec<Vec<f32>>>;
}

fn session(path: &Path, ort_lib: &Path, threads: usize) -> anyhow::Result<ort::session::Session> {
    let env = init_ort(ort_lib)?;
    let mut b = ort::session::Session::builder(env)
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    b.commit_from_file(path)
        .map_err(|e| anyhow::anyhow!("loading {}: {e}", path.display()))
}

fn threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16))
        .unwrap_or(4)
}

fn model_id(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "face".into())
}

/// SCRFD (InsightFace `det_10g`): 3 strides × (scores, boxes, landmarks), 2 anchors per
/// location, inputs `(x − 127.5) / 128`, RGB.
pub struct Scrfd {
    session: Mutex<ort::session::Session>,
    id: String,
}

impl Scrfd {
    pub fn load(path: &Path, ort_lib: &Path) -> anyhow::Result<Self> {
        let s = session(path, ort_lib, threads())?;
        anyhow::ensure!(
            s.outputs().len() == 9,
            "{}: expected an SCRFD model with 9 outputs (scores, boxes, landmarks × 3 strides), got {}",
            path.display(),
            s.outputs().len()
        );
        Ok(Self {
            session: Mutex::new(s),
            id: model_id(path),
        })
    }
}

/// Intersection over union of two `x0, y0, x1, y1` boxes.
pub fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let ix = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let iy = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    let inter = ix * iy;
    let ua = (a[2] - a[0]) * (a[3] - a[1]) + (b[2] - b[0]) * (b[3] - b[1]) - inter;
    if ua <= 0.0 { 0.0 } else { inter / ua }
}

/// Greedy non-maximum suppression, best score first.
pub fn nms(mut faces: Vec<RawFace>, thr: f32) -> Vec<RawFace> {
    faces.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<RawFace> = Vec::new();
    for f in faces {
        if keep.iter().all(|k| iou(&k.bbox, &f.bbox) <= thr) {
            keep.push(f);
        }
    }
    keep
}

impl FaceDetector for Scrfd {
    fn model_id(&self) -> &str {
        &self.id
    }

    fn detect(
        &self,
        rgb: &[u8],
        w: usize,
        h: usize,
        min_score: f32,
    ) -> anyhow::Result<Vec<RawFace>> {
        anyhow::ensure!(
            w.is_multiple_of(32) && h.is_multiple_of(32),
            "detector input must be /32"
        );
        anyhow::ensure!(rgb.len() == w * h * 3, "bad image size");
        let plane = w * h;
        let mut data = vec![0f32; 3 * plane];
        for (i, px) in rgb.as_chunks::<3>().0.iter().enumerate() {
            for c in 0..3 {
                data[c * plane + i] = (px[c] as f32 - 127.5) / 128.0;
            }
        }
        let t = ort::value::Tensor::from_array(([1usize, 3, h, w], data))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut s = self.session.lock().unwrap();
        let res = s
            .run(ort::inputs![t])
            .map_err(|e| anyhow::anyhow!("scrfd: {e}"))?;
        let mut out = Vec::new();
        for (i, stride) in [8usize, 16, 32].into_iter().enumerate() {
            let (_, sc) = res[i]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let (_, bb) = res[i + 3]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let (_, kp) = res[i + 6]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let (fw, fh) = (w / stride, h / stride);
            let n = fw * fh * 2;
            anyhow::ensure!(
                sc.len() == n && bb.len() == 4 * n && kp.len() == 10 * n,
                "unexpected SCRFD output size at stride {stride}"
            );
            let st = stride as f32;
            for k in 0..n {
                let score = sc[k];
                if score < min_score {
                    continue;
                }
                let loc = k / 2;
                let (cx, cy) = ((loc % fw) as f32 * st, (loc / fw) as f32 * st);
                let b = &bb[4 * k..4 * k + 4];
                let p = &kp[10 * k..10 * k + 10];
                out.push(RawFace {
                    bbox: [
                        cx - b[0] * st,
                        cy - b[1] * st,
                        cx + b[2] * st,
                        cy + b[3] * st,
                    ],
                    kps: std::array::from_fn(|j| [cx + p[2 * j] * st, cy + p[2 * j + 1] * st]),
                    score,
                });
            }
        }
        Ok(nms(out, 0.4))
    }
}

/// ArcFace (InsightFace `w600k_r50`): 112×112 RGB, `(x − 127.5) / 127.5` → 512-d.
pub struct ArcFace {
    session: Mutex<ort::session::Session>,
    id: String,
}

impl ArcFace {
    pub fn load(path: &Path, ort_lib: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            session: Mutex::new(session(path, ort_lib, threads())?),
            id: model_id(path),
        })
    }
}

impl FaceEmbedder for ArcFace {
    fn model_id(&self) -> &str {
        &self.id
    }

    fn embed(&self, crops: &[Vec<u8>]) -> anyhow::Result<Vec<Vec<f32>>> {
        let plane = CROP * CROP;
        let mut out = Vec::with_capacity(crops.len());
        for batch in crops.chunks(16) {
            let mut data = vec![0f32; batch.len() * 3 * plane];
            for (b, crop) in batch.iter().enumerate() {
                anyhow::ensure!(crop.len() == plane * 3, "bad crop size");
                for (i, px) in crop.as_chunks::<3>().0.iter().enumerate() {
                    for c in 0..3 {
                        data[b * 3 * plane + c * plane + i] = (px[c] as f32 - 127.5) / 127.5;
                    }
                }
            }
            let t = ort::value::Tensor::from_array(([batch.len(), 3, CROP, CROP], data))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let mut s = self.session.lock().unwrap();
            let res = s
                .run(ort::inputs![t])
                .map_err(|e| anyhow::anyhow!("arcface: {e}"))?;
            let (shape, v) = res[0]
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let dim = *shape.last().context("empty shape")? as usize;
            anyhow::ensure!(v.len() == batch.len() * dim, "unexpected ArcFace output");
            out.extend(v.chunks(dim).map(|r| normalize(r.to_vec())));
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------------------
// Pure image maths.

/// A 2-D similarity transform `[a −b tx; b a ty]` (scale + rotation + translation).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Similarity {
    pub a: f32,
    pub b: f32,
    pub tx: f32,
    pub ty: f32,
}

impl Similarity {
    pub fn apply(&self, p: [f32; 2]) -> [f32; 2] {
        [
            self.a * p[0] - self.b * p[1] + self.tx,
            self.b * p[0] + self.a * p[1] + self.ty,
        ]
    }
    pub fn inverse(&self) -> Similarity {
        let d = self.a * self.a + self.b * self.b;
        let (a, b) = (self.a / d, -self.b / d);
        Similarity {
            a,
            b,
            tx: -(a * self.tx - b * self.ty),
            ty: -(b * self.tx + a * self.ty),
        }
    }
    pub fn scale(&self) -> f32 {
        (self.a * self.a + self.b * self.b).sqrt()
    }
}

/// Least-squares similarity transform mapping `src` onto `dst` (no reflection).
pub fn estimate_similarity(src: &[[f32; 2]], dst: &[[f32; 2]]) -> Similarity {
    let n = src.len().min(dst.len()).max(1) as f32;
    let mean = |v: &[[f32; 2]]| {
        let (sx, sy) = v.iter().fold((0.0, 0.0), |a, p| (a.0 + p[0], a.1 + p[1]));
        [sx / n, sy / n]
    };
    let (ms, md) = (mean(src), mean(dst));
    let (mut num_a, mut num_b, mut den) = (0f32, 0f32, 0f32);
    for (p, q) in src.iter().zip(dst) {
        let (px, py) = (p[0] - ms[0], p[1] - ms[1]);
        let (qx, qy) = (q[0] - md[0], q[1] - md[1]);
        num_a += px * qx + py * qy;
        num_b += px * qy - py * qx;
        den += px * px + py * py;
    }
    let den = den.max(1e-6);
    let (a, b) = (num_a / den, num_b / den);
    Similarity {
        a,
        b,
        tx: md[0] - (a * ms[0] - b * ms[1]),
        ty: md[1] - (b * ms[0] + a * ms[1]),
    }
}

/// Warp an RGB24 image (`w × h`) into an `out × out` crop with `m` mapping image → crop
/// (bilinear; outside the image is black).
pub fn warp(rgb: &[u8], w: usize, h: usize, m: &Similarity, out: usize) -> Vec<u8> {
    let inv = m.inverse();
    let mut o = vec![0u8; out * out * 3];
    for v in 0..out {
        for u in 0..out {
            let [x, y] = inv.apply([u as f32 + 0.5, v as f32 + 0.5]);
            let (x, y) = (x - 0.5, y - 0.5);
            if x < 0.0 || y < 0.0 || x > (w - 1) as f32 || y > (h - 1) as f32 {
                continue;
            }
            let (x0, y0) = (x.floor() as usize, y.floor() as usize);
            let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
            let (fx, fy) = (x - x0 as f32, y - y0 as f32);
            for c in 0..3 {
                let p = |xx: usize, yy: usize| rgb[(yy * w + xx) * 3 + c] as f32;
                let top = p(x0, y0) * (1.0 - fx) + p(x1, y0) * fx;
                let bot = p(x0, y1) * (1.0 - fx) + p(x1, y1) * fx;
                o[(v * out + u) * 3 + c] = (top * (1.0 - fy) + bot * fy).round() as u8;
            }
        }
    }
    o
}

/// The aligned 112×112 ArcFace crop of a face whose landmarks are in `rgb`'s coordinates.
pub fn align(rgb: &[u8], w: usize, h: usize, kps: &[[f32; 2]; 5]) -> Vec<u8> {
    let m = estimate_similarity(kps, &ARC_TEMPLATE);
    warp(rgb, w, h, &m, CROP)
}

/// Luma of an RGB24 image.
pub fn luma(rgb: &[u8]) -> Vec<u8> {
    rgb.as_chunks::<3>()
        .0
        .iter()
        .map(|p| ((p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29) >> 8) as u8)
        .collect()
}

/// Box filter downscale of RGB24 `w × h` by an integer-free factor into `ow × oh`.
pub fn downscale(rgb: &[u8], w: usize, h: usize, ow: usize, oh: usize) -> Vec<u8> {
    let mut out = vec![0u8; ow * oh * 3];
    for oy in 0..oh {
        let y0 = oy * h / oh;
        let y1 = ((oy + 1) * h / oh).max(y0 + 1).min(h);
        for ox in 0..ow {
            let x0 = ox * w / ow;
            let x1 = ((ox + 1) * w / ow).max(x0 + 1).min(w);
            let mut acc = [0u32; 3];
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * w + x) * 3;
                    for c in 0..3 {
                        acc[c] += rgb[p + c] as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            for c in 0..3 {
                out[(oy * ow + ox) * 3 + c] = (acc[c] / n) as u8;
            }
        }
    }
    out
}

/// Mean of `luma` over a rectangle of a `CROP`-wide image.
fn box_mean(l: &[u8], x0: usize, y0: usize, x1: usize, y1: usize) -> f32 {
    let mut s = 0u32;
    for y in y0..y1 {
        for x in x0..x1 {
            s += l[y * CROP + x] as u32;
        }
    }
    s as f32 / ((x1 - x0) * (y1 - y0)).max(1) as f32
}

/// Mean absolute difference of two aligned crops' luma over a rectangle.
fn box_diff(a: &[u8], b: &[u8], x0: usize, y0: usize, x1: usize, y1: usize) -> f32 {
    let mut s = 0u32;
    for y in y0..y1 {
        for x in x0..x1 {
            s += (a[y * CROP + x] as i32 - b[y * CROP + x] as i32).unsigned_abs();
        }
    }
    s as f32 / ((x1 - x0) * (y1 - y0)).max(1) as f32
}

/// Mouth region of an aligned crop (around the template's mouth corners).
const MOUTH: (usize, usize, usize, usize) = (34, 80, 78, 104);
/// Upper face (eyes and brows), the reference for global change.
const UPPER: (usize, usize, usize, usize) = (24, 36, 88, 62);

/// How much the mouth changed between two aligned crops (luma), beyond the change of the
/// upper face (head motion, lighting, compression): ≥ 0, in luma levels.
pub fn mouth_activity(prev: &[u8], cur: &[u8]) -> f32 {
    let m = box_diff(prev, cur, MOUTH.0, MOUTH.1, MOUTH.2, MOUTH.3);
    let u = box_diff(prev, cur, UPPER.0, UPPER.1, UPPER.2, UPPER.3);
    (m - u).max(0.0)
}

/// Mean absolute luma change of the whole aligned face between two samples.
pub fn texture_change(prev: &[u8], cur: &[u8]) -> f32 {
    box_diff(prev, cur, 16, 16, 96, 108)
}

/// Variance of the Laplacian of an aligned crop's luma (central region).
pub fn crop_sharpness(l: &[u8]) -> f32 {
    let (mut sum, mut sq, mut n) = (0f64, 0f64, 0f64);
    for y in 20..100 {
        for x in 20..92 {
            let c = l[y * CROP + x] as f64;
            let v = l[y * CROP + x - 1] as f64
                + l[y * CROP + x + 1] as f64
                + l[(y - 1) * CROP + x] as f64
                + l[(y + 1) * CROP + x] as f64
                - 4.0 * c;
            sum += v;
            sq += v * v;
            n += 1.0;
        }
    }
    let m = sum / n;
    (sq / n - m * m) as f32
}

/// The parts of a face's quality (each 0..1; `quality` is their product).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize)]
pub struct Quality {
    pub size: f32,
    pub pose: f32,
    pub sharp: f32,
    /// 0.5 when the eyes look covered (sunglasses), else 1.
    pub eyes: f32,
    pub score: f32,
    pub quality: f32,
    /// Yaw proxy: nose offset from the eyes' midpoint in eye distances (0 = frontal).
    pub yaw: f32,
}

/// Quality of one detection: `width` in proxy pixels, landmarks in any frame, the aligned
/// crop's luma (when the face was big enough to be embedded).
pub fn quality(width: f32, kps: &[[f32; 2]; 5], score: f32, crop_luma: Option<&[u8]>) -> Quality {
    let size = (width / 80.0).clamp(0.0, 1.0).sqrt();
    let (le, re, nose, lm, rm) = (kps[0], kps[1], kps[2], kps[3], kps[4]);
    let eye_mid = [(le[0] + re[0]) / 2.0, (le[1] + re[1]) / 2.0];
    let eye_d = ((re[0] - le[0]).powi(2) + (re[1] - le[1]).powi(2))
        .sqrt()
        .max(1e-3);
    // Distance of the nose from the eye line's perpendicular bisector (yaw), and its
    // height between the eyes and the mouth (pitch).
    let ex = [(re[0] - le[0]) / eye_d, (re[1] - le[1]) / eye_d];
    let yaw = ((nose[0] - eye_mid[0]) * ex[0] + (nose[1] - eye_mid[1]) * ex[1]) / eye_d;
    let mouth_mid = [(lm[0] + rm[0]) / 2.0, (lm[1] + rm[1]) / 2.0];
    let down = [-ex[1], ex[0]];
    let mouth_h =
        ((mouth_mid[0] - eye_mid[0]) * down[0] + (mouth_mid[1] - eye_mid[1]) * down[1]).max(1e-3);
    let nose_h = (nose[0] - eye_mid[0]) * down[0] + (nose[1] - eye_mid[1]) * down[1];
    let pitch = nose_h / mouth_h;
    let yaw_f = (1.0 - yaw.abs() / 0.55).clamp(0.0, 1.0);
    let pitch_f = (1.0 - (pitch - 0.55).abs() / 0.4).clamp(0.0, 1.0);
    let pose = yaw_f * pitch_f.sqrt();
    let (sharp, eyes) = match crop_luma {
        Some(l) => {
            let s = (crop_sharpness(l) / 120.0).clamp(0.25, 1.0);
            let eye_l = box_mean(l, 28, 42, 50, 60);
            let eye_r = box_mean(l, 62, 42, 84, 60);
            let cheeks = (box_mean(l, 26, 66, 44, 82) + box_mean(l, 68, 66, 86, 82)) / 2.0;
            let covered = cheeks > 30.0 && (eye_l + eye_r) / 2.0 < 0.45 * cheeks;
            (s, if covered { 0.5 } else { 1.0 })
        }
        None => (0.5, 1.0),
    };
    let score_f = ((score - 0.45) / 0.35).clamp(0.3, 1.0);
    Quality {
        size,
        pose,
        sharp,
        eyes,
        score: score_f,
        quality: size * pose * sharp * eyes * score_f,
        yaw,
    }
}

/// Landmark shape in face-normalised coordinates (eye distance = 1, origin at the eyes'
/// midpoint, x along the eye line): nose and mouth corners. A photo moving rigidly keeps
/// this constant; a live face doesn't.
pub fn landmark_shape(kps: &[[f32; 2]; 5]) -> [f32; 6] {
    let (le, re) = (kps[0], kps[1]);
    let mid = [(le[0] + re[0]) / 2.0, (le[1] + re[1]) / 2.0];
    let d = ((re[0] - le[0]).powi(2) + (re[1] - le[1]).powi(2))
        .sqrt()
        .max(1e-3);
    let ex = [(re[0] - le[0]) / d, (re[1] - le[1]) / d];
    let ey = [-ex[1], ex[0]];
    let f = |p: [f32; 2]| {
        let v = [p[0] - mid[0], p[1] - mid[1]];
        [
            (v[0] * ex[0] + v[1] * ex[1]) / d,
            (v[0] * ey[0] + v[1] * ey[1]) / d,
        ]
    };
    let (n, l, r) = (f(kps[2]), f(kps[3]), f(kps[4]));
    [n[0], n[1], l[0], l[1], r[0], r[1]]
}

/// Is the face box (detector-image pixels) inside a screen or picture frame: a strong,
/// straight edge on all four sides within a few face sizes. `gray` is `w × h` luma.
pub fn in_frame_rect(gray: &[u8], w: usize, h: usize, bbox: &[f32; 4]) -> bool {
    let (x0, y0, x1, y1) = (bbox[0], bbox[1], bbox[2], bbox[3]);
    let (fw, fh) = ((x1 - x0).max(4.0), (y1 - y0).max(4.0));
    let clampx = |v: f32| v.clamp(1.0, (w - 2) as f32) as usize;
    let clampy = |v: f32| v.clamp(1.0, (h - 2) as f32) as usize;
    const EDGE: i32 = 28;
    const COVER: f32 = 0.8;
    // Horizontal edge rows (top/bottom): coverage over the face's column span ± ½ width.
    let (cx0, cx1) = (clampx(x0 - 0.5 * fw), clampx(x1 + 0.5 * fw));
    let row_cover = |y: usize| {
        let mut hit = 0;
        for x in cx0..cx1 {
            let d = gray[(y + 1) * w + x] as i32 - gray[(y - 1) * w + x] as i32;
            if d.abs() >= EDGE {
                hit += 1;
            }
        }
        hit as f32 / (cx1 - cx0).max(1) as f32
    };
    let (ry0, ry1) = (clampy(y0 - 0.5 * fh), clampy(y1 + 0.5 * fh));
    let col_cover = |x: usize| {
        let mut hit = 0;
        for y in ry0..ry1 {
            let d = gray[y * w + x + 1] as i32 - gray[y * w + x - 1] as i32;
            if d.abs() >= EDGE {
                hit += 1;
            }
        }
        hit as f32 / (ry1 - ry0).max(1) as f32
    };
    if cx1 <= cx0 + 2 || ry1 <= ry0 + 2 {
        return false;
    }
    let side = |from: f32, to: f32, horizontal: bool| -> bool {
        let (a, b) = if horizontal {
            (clampy(from.min(to)), clampy(from.max(to)))
        } else {
            (clampx(from.min(to)), clampx(from.max(to)))
        };
        if b <= a {
            return false;
        }
        (a..=b).any(|i| {
            if horizontal {
                row_cover(i) >= COVER
            } else {
                col_cover(i) >= COVER
            }
        })
    };
    // The rectangle hugs the face loosely: each side 0.3–3 face sizes away.
    side(y0 - 0.3 * fh, y0 - 3.0 * fh, true)
        && side(y1 + 0.3 * fh, y1 + 4.0 * fh, true)
        && side(x0 - 0.3 * fw, x0 - 3.0 * fw, false)
        && side(x1 + 0.3 * fw, x1 + 3.0 * fw, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similarity_round_trips() {
        let m = Similarity {
            a: 0.8,
            b: 0.3,
            tx: 5.0,
            ty: -2.0,
        };
        let src = [
            [10.0, 20.0],
            [30.0, 22.0],
            [20.0, 35.0],
            [12.0, 48.0],
            [28.0, 47.0],
        ];
        let dst: Vec<[f32; 2]> = src.iter().map(|p| m.apply(*p)).collect();
        let e = estimate_similarity(&src, &dst);
        assert!(
            (e.a - m.a).abs() < 1e-4 && (e.b - m.b).abs() < 1e-4,
            "{e:?}"
        );
        assert!((e.tx - m.tx).abs() < 1e-3 && (e.ty - m.ty).abs() < 1e-3);
        let back = e.inverse().apply(e.apply([3.0, 4.0]));
        assert!((back[0] - 3.0).abs() < 1e-4 && (back[1] - 4.0).abs() < 1e-4);
    }

    #[test]
    fn align_maps_landmarks_to_template() {
        // A synthetic image with bright dots at known landmarks, scaled 2× and shifted.
        let (w, h) = (300usize, 300usize);
        let kps: [[f32; 2]; 5] = ARC_TEMPLATE.map(|p| [p[0] * 2.0 + 40.0, p[1] * 2.0 + 30.0]);
        let mut img = vec![0u8; w * h * 3];
        for p in &kps {
            for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    let (x, y) = ((p[0] as i32 + dx) as usize, (p[1] as i32 + dy) as usize);
                    img[(y * w + x) * 3..(y * w + x) * 3 + 3].copy_from_slice(&[255, 255, 255]);
                }
            }
        }
        let crop = align(&img, w, h, &kps);
        let l = luma(&crop);
        for t in ARC_TEMPLATE {
            let (x, y) = (t[0] as usize, t[1] as usize);
            assert!(
                l[y * CROP + x] > 150,
                "landmark {t:?} not bright in the crop"
            );
        }
    }

    #[test]
    fn nms_and_iou() {
        let f = |b: [f32; 4], s: f32| RawFace {
            bbox: b,
            kps: [[0.0; 2]; 5],
            score: s,
        };
        assert!((iou(&[0.0, 0.0, 10.0, 10.0], &[5.0, 0.0, 15.0, 10.0]) - 1.0 / 3.0).abs() < 1e-5);
        let k = nms(
            vec![
                f([0.0, 0.0, 10.0, 10.0], 0.6),
                f([1.0, 0.0, 11.0, 10.0], 0.9),
                f([50.0, 50.0, 60.0, 60.0], 0.7),
            ],
            0.4,
        );
        assert_eq!(k.len(), 2);
        assert_eq!(k[0].score, 0.9);
    }

    #[test]
    fn quality_prefers_big_frontal_faces() {
        let frontal = ARC_TEMPLATE;
        let mut turned = ARC_TEMPLATE;
        turned[2][0] += 25.0; // nose far to one side: a profile
        let q1 = quality(120.0, &frontal, 0.85, None);
        let q2 = quality(120.0, &turned, 0.85, None);
        let q3 = quality(30.0, &frontal, 0.85, None);
        assert!(q1.quality > 2.0 * q2.quality, "{q1:?} {q2:?}");
        assert!(q1.quality > q3.quality);
        assert!(q1.yaw.abs() < 0.05);
    }

    #[test]
    fn sunglasses_lower_quality() {
        let mut crop = vec![150u8; CROP * CROP];
        // Texture so the crop isn't flat.
        for (i, v) in crop.iter_mut().enumerate() {
            *v = v.wrapping_add(((i * 7919) % 23) as u8);
        }
        let open = quality(120.0, &ARC_TEMPLATE, 0.85, Some(&crop));
        for y in 40..62 {
            for x in 26..86 {
                crop[y * CROP + x] = 15;
            }
        }
        let shades = quality(120.0, &ARC_TEMPLATE, 0.85, Some(&crop));
        assert_eq!(shades.eyes, 0.5);
        assert!(shades.quality < open.quality);
    }

    #[test]
    fn mouth_activity_ignores_global_change() {
        let a = vec![100u8; CROP * CROP];
        let mut b = a.clone();
        for y in MOUTH.1..MOUTH.3 {
            for x in MOUTH.0..MOUTH.2 {
                b[y * CROP + x] = 40; // the mouth opened
            }
        }
        assert!(mouth_activity(&a, &b) > 40.0);
        let brighter: Vec<u8> = a.iter().map(|v| v + 30).collect();
        assert!(
            mouth_activity(&a, &brighter) < 1.0,
            "lighting change is not speech"
        );
    }

    #[test]
    fn faces_inside_a_screen_are_found() {
        let (w, h) = (400usize, 300usize);
        let mut g = vec![120u8; w * h];
        let face = [180.0, 110.0, 220.0, 160.0];
        assert!(!in_frame_rect(&g, w, h, &face));
        // A dark bezel rectangle around it with a bright picture inside.
        for y in 40..260 {
            for x in 100..300 {
                let border = !(50..250).contains(&y) || !(110..290).contains(&x);
                g[y * w + x] = if border { 10 } else { 200 };
            }
        }
        assert!(in_frame_rect(&g, w, h, &face));
        // Only a door frame (two vertical edges): not a screen.
        let mut d = vec![120u8; w * h];
        for y in 0..h {
            for x in 140..150 {
                d[y * w + x] = 20;
            }
            for x in 250..260 {
                d[y * w + x] = 20;
            }
        }
        assert!(!in_frame_rect(&d, w, h, &face));
    }
}
