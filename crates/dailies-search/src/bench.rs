//! Synthetic library data for search latency measurements (P7): clips with scenes,
//! captions, transcript lines, chunks and random unit vectors in the vector tables of the
//! given models. Used by the tests and the eval's latency run; never by the app.

use chrono::NaiveDate;
use dailies_core::Db;
use dailies_core::db::{VecKind, f32_blob};

const WORDS: &[&str] = &[
    "beach", "kitchen", "birthday", "cake", "park", "bench", "children", "dog", "car", "street",
    "scooter", "mountain", "snow", "market", "coffee", "airport", "hotel", "pool", "guitar",
    "music", "laughing", "running", "table", "window", "boxes", "bedroom", "camera", "tripod",
];

/// Mixed queries for latency runs: words, scenes, phrases, questions, filters, exclusions.
pub const LATENCY_QUERIES: &[&str] = &[
    "kids on a bench",
    "scooter",
    "the other microphone",
    "birthday cake in the kitchen",
    "\"coffee market\"",
    "dog running on the beach last month",
    "snow mountain dlog",
    "guitar music -laughing",
    "when did we talk about the airport",
    "boxes in the bedroom in march",
    "that time we got lost hiking in the snow",
    "camera on a tripod",
];

/// Add `clips` clips with `per_clip` 15 s scenes each: a caption, a 768-d image vector and
/// a 1024-d caption vector per scene, two transcript lines and one chunk (1024-d vector)
/// per scene. Random unit vectors cost the same brute-force scan as real ones. Tables are
/// `segment_image_vec__<image_model>` etc., created if missing. Deterministic.
pub async fn add_synthetic(
    db: &Db,
    clips: usize,
    per_clip: usize,
    image_model: &str,
    text_model: &str,
) -> anyhow::Result<()> {
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let unit = |dim: usize, next: &mut dyn FnMut() -> u64| -> Vec<f32> {
        let v: Vec<f32> = (0..dim)
            .map(|_| (next() % 2000) as f32 / 1000.0 - 1.0)
            .collect();
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    };
    let img = db
        .ensure_vec_table(VecKind::SegmentImage, image_model, 768)
        .await?;
    let txt = db
        .ensure_vec_table(VecKind::SegmentText, text_model, 1024)
        .await?;
    let chk = db
        .ensure_vec_table(VecKind::TranscriptChunk, text_model, 1024)
        .await?;
    let mut tx = db.pool().begin_with("BEGIN IMMEDIATE").await?;
    for c in 0..clips {
        let date = NaiveDate::from_ymd_opt(2026, 1, 1).expect("date")
            + chrono::Duration::days((c % 320) as i64);
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO clips (original_name, local_date, start_utc, duration_s, color_profile, ingested_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 0) RETURNING id",
        )
        .bind(format!("SYN_{c:05}.MP4"))
        .bind(date.to_string())
        .bind(1_767_225_600_000i64 + c as i64 * 3_600_000)
        .bind(per_clip as f64 * 15.0)
        .bind(["dlog", "dlog2", "rec709", "hlg"][c % 4])
        .fetch_one(&mut *tx)
        .await?;
        for i in 0..per_clip {
            let t0 = i as f64 * 15.0;
            let words: Vec<&str> = (0..12)
                .map(|_| WORDS[(next() % WORDS.len() as u64) as usize])
                .collect();
            let caption = format!("A scene with {}.", words.join(" "));
            let seg: i64 = sqlx::query_scalar(
                "INSERT INTO segments (clip_id, idx, t0, t1, kind, caption, pipeline_version)
                 VALUES (?1, ?2, ?3, ?4, 'scene', ?5, 'syn') RETURNING id",
            )
            .bind(id)
            .bind(i as i64)
            .bind(t0)
            .bind(t0 + 15.0)
            .bind(&caption)
            .fetch_one(&mut *tx)
            .await?;
            for (t, dim) in [(&img, 768), (&txt, 1024)] {
                sqlx::query(&format!(
                    "INSERT INTO vec.{t} (rowid, embedding) VALUES (?1, ?2)"
                ))
                .bind(seg)
                .bind(f32_blob(&unit(dim, &mut next)))
                .execute(&mut *tx)
                .await?;
            }
            let said = words[..6].join(" ");
            for j in 0..2 {
                sqlx::query(
                    "INSERT INTO transcript_lines (clip_id, t0, t1, text, lang, pipeline_version)
                     VALUES (?1, ?2, ?3, ?4, 'en', 'syn')",
                )
                .bind(id)
                .bind(t0 + j as f64 * 5.0)
                .bind(t0 + j as f64 * 5.0 + 4.0)
                .bind(&said)
                .execute(&mut *tx)
                .await?;
            }
            let chunk: i64 = sqlx::query_scalar(
                "INSERT INTO transcript_chunks (clip_id, t0, t1, text, pipeline_version)
                 VALUES (?1, ?2, ?3, ?4, 'syn') RETURNING id",
            )
            .bind(id)
            .bind(t0)
            .bind(t0 + 9.0)
            .bind(&said)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(&format!(
                "INSERT INTO vec.{chk} (rowid, embedding) VALUES (?1, ?2)"
            ))
            .bind(chunk)
            .bind(f32_blob(&unit(1024, &mut next)))
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}
