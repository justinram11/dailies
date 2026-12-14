//! The clip detail read model with Phase 4 data (P4-T1..T3): audio setup, transcript
//! summary, speakers and speaker-labelled lines, as the detail panel gets them.

use dailies_core::{Db, Library};
use dailies_service::views;

#[tokio::test]
async fn clip_detail_carries_audio_transcript_and_speakers() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::new(dir.path().join("lib"));
    lib.create_tree().unwrap();
    let db = Db::open(&lib).await.unwrap();
    let p = db.pool();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO clips (original_name, ingested_at, audio_setup) VALUES ('DJI_0017.MP4', 0, 'two_mics') RETURNING id",
    )
    .fetch_one(p)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO audio_tracks (clip_id, source, setup, channels, kept, sample_rate, duration_s, time_scale, pipeline_version)
         VALUES (?1, 'mp4', 'two_mics', 2, 'both', 16000, 13.2, 1, 'v')",
    )
    .bind(id)
    .execute(p)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO transcripts (clip_id, language, speech_s, lines, words, dropped, model, pipeline_version)
         VALUES (?1, 'en', 12.8, 2, 11, 1, 'ggml-large-v3-turbo', 'v')",
    )
    .bind(id)
    .execute(p)
    .await
    .unwrap();
    let track: i64 = sqlx::query_scalar(
        "INSERT INTO speaker_tracks (clip_id, local_label, channel, speech_s, pipeline_version)
         VALUES (?1, 'Speaker 1', 1, 5.0, 'v') RETURNING id",
    )
    .bind(id)
    .fetch_one(p)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO speaker_turns (clip_id, speaker_track_id, t0, t1) VALUES (?1, ?2, 1.0, 6.0)",
    )
    .bind(id)
    .bind(track)
    .execute(p)
    .await
    .unwrap();
    for (t0, text, sp, low) in [
        (
            1.2,
            "Alright, we've now got potentially another microphone.",
            Some(track),
            0,
        ),
        (8.9, "And the other microphone.", None, 1),
    ] {
        sqlx::query(
            "INSERT INTO transcript_lines (clip_id, t0, t1, text, speaker_track_id, channel, low_conf, pipeline_version)
             VALUES (?1, ?2, ?2 + 2, ?3, ?4, 1, ?5, 'v')",
        )
        .bind(id)
        .bind(t0)
        .bind(text)
        .bind(sp)
        .bind(low)
        .execute(p)
        .await
        .unwrap();
    }
    let d = views::clip_detail(&db, "", id).await.unwrap().unwrap();
    let a = d.audio.unwrap();
    assert_eq!(
        (a.setup.as_str(), a.channels, a.kept.as_str()),
        ("two_mics", 2, "both")
    );
    assert_eq!(d.extra.audio_setup, "two_mics");
    let t = d.transcript.unwrap();
    assert_eq!(
        (t.lines, t.dropped, t.language.as_deref()),
        (2, 1, Some("en"))
    );
    assert_eq!(d.speakers.len(), 1);
    assert_eq!(
        (
            d.speakers[0].label.as_str(),
            d.speakers[0].channel,
            d.speakers[0].turns,
            d.speakers[0].lines
        ),
        ("Speaker 1", Some(1), 1, 1)
    );
    assert_eq!(d.lines.len(), 2);
    assert_eq!(d.lines[0].speaker.as_deref(), Some("Speaker 1"));
    assert_eq!(d.lines[0].speaker_id, Some(track));
    assert!(!d.lines[0].low_conf && d.lines[1].low_conf);
    // The JSON the UI gets uses camelCase.
    let j = serde_json::to_value(&d.lines[1]).unwrap();
    assert_eq!(j["lowConf"], true);
    assert_eq!(j["channel"], 1);
    db.close().await;
}
