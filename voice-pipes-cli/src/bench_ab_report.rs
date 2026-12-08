//! Self-contained offline HTML report writer for `voice-pipes bench-ab`.
//!
//! Embeds persisted WAVs as `data:audio/wav;base64,...` so anyone can open the
//! single `.html` file locally or share it in a PR/Slack with zero server needed.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use base64::Engine as _;
use serde_json::Value;

fn esc_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn fmt_opt_ms(v: Option<f64>) -> String {
    v.map_or_else(|| "—".into(), |ms| format!("{ms:.0} ms"))
}

fn fmt_opt_pct(v: Option<f64>) -> String {
    v.map_or_else(|| "—".into(), |r| format!("{:.1}%", r * 100.0))
}

fn fmt_opt_rtf(v: Option<f64>) -> String {
    v.map_or_else(|| "—".into(), |r| format!("{r:.3}"))
}

fn embed_wav_data_uri(path: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(format!("data:audio/wav;base64,{b64}"))
}

fn render_diff_html(entry: &Value) -> String {
    if let Some(judges) = entry.get("judge_scores").and_then(Value::as_object) {
        let mut out = String::new();
        for (j_name, j_val) in judges {
            let wer = fmt_opt_pct(j_val.get("wer").and_then(Value::as_f64));
            let _ = write!(
                out,
                "<div class='tx'><span class='j'>{}: ({wer})</span> ",
                esc_html(j_name)
            );
            if let Some(tokens) = j_val.get("diff").and_then(Value::as_array)
                && !tokens.is_empty()
            {
                for tok in tokens {
                    let txt = esc_html(tok.get("text").and_then(Value::as_str).unwrap_or(""));
                    match tok.get("kind").and_then(Value::as_str) {
                        Some("del") => {
                            let _ = write!(out, "<del>{txt}</del> ");
                        }
                        Some("ins") => {
                            let _ = write!(out, "<mark>{txt}</mark> ");
                        }
                        _ => {
                            let _ = write!(out, "{txt} ");
                        }
                    }
                }
            } else {
                let tx = esc_html(
                    j_val
                        .get("transcript")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
                let _ = write!(out, "<em>{tx}</em>");
            }
            out.push_str("</div>");
        }
        return out;
    }
    entry
        .get("transcript")
        .and_then(Value::as_str)
        .map(|t| format!("<div class='tx'><em>{}</em></div>", esc_html(t)))
        .unwrap_or_default()
}

fn render_cell_html(entry: Option<&Value>) -> String {
    let Some(e) = entry else {
        return "<td>—</td>".into();
    };
    if let Some(err) = e.get("error").and_then(Value::as_str) {
        return format!("<td class='err'>Error: {}</td>", esc_html(err));
    }
    let wer = fmt_opt_pct(e.get("wer").and_then(Value::as_f64));
    let ttfb = fmt_opt_ms(
        e.get("audible_ttfb_ms")
            .or_else(|| e.get("ttfb_ms"))
            .and_then(Value::as_f64),
    );
    let rtf = fmt_opt_rtf(e.get("rtf").and_then(Value::as_f64));
    let audio = e
        .get("audio_path")
        .and_then(Value::as_str)
        .and_then(embed_wav_data_uri)
        .map(|uri| format!("<audio controls preload='none' src='{uri}'></audio>"))
        .unwrap_or_default();
    let diff = render_diff_html(e);
    format!(
        "<td><div class='meta'><b>WER {wer}</b> · TTFB {ttfb} · RTF {rtf}</div>{audio}{diff}</td>"
    )
}

fn write_summary_table(html: &mut String, variants: &[Value]) {
    html.push_str("<table><thead><tr><th>Variant</th><th>P50 TTFB</th><th>P50 Audible</th><th>Avg RTF</th><th>Avg WER</th><th>Failures</th></tr></thead><tbody>");
    for vr in variants {
        let name = esc_html(
            vr.get("variant_name")
                .and_then(Value::as_str)
                .unwrap_or("—"),
        );
        let s = vr.get("summary").unwrap_or(&Value::Null);
        let ttfb = fmt_opt_ms(s.get("p50_tts_ttfb_ms").and_then(Value::as_f64));
        let aud = fmt_opt_ms(s.get("p50_tts_audible_ttfb_ms").and_then(Value::as_f64));
        let rtf = fmt_opt_rtf(s.get("avg_tts_rtf").and_then(Value::as_f64));
        let wer = fmt_opt_pct(s.get("avg_wer").and_then(Value::as_f64));
        let fail = fmt_opt_pct(
            s.get("tts_failure_rate")
                .and_then(Value::as_f64)
                .or(Some(0.0)),
        );
        let _ = write!(
            html,
            "<tr><td><b>{name}</b></td><td>{ttfb}</td><td>{aud}</td><td>{rtf}</td><td><b>{wer}</b></td><td>{fail}</td></tr>"
        );
    }
    html.push_str("</tbody></table>");
}

fn write_utterance_table(html: &mut String, variants: &[Value]) {
    let mut ordered_ids: Vec<String> = Vec::new();
    let mut texts: BTreeMap<String, String> = BTreeMap::new();
    let mut by_variant: Vec<BTreeMap<String, &Value>> = Vec::with_capacity(variants.len());

    for vr in variants {
        let mut map = BTreeMap::new();
        if let Some(entries) = vr
            .pointer("/scenarios/0/tts_entries")
            .and_then(Value::as_array)
        {
            for e in entries {
                if let Some(id) = e.get("entry_id").and_then(Value::as_str) {
                    if !texts.contains_key(id) {
                        ordered_ids.push(id.to_string());
                        let txt = e.get("text").and_then(Value::as_str).unwrap_or("");
                        texts.insert(id.to_string(), txt.to_string());
                    }
                    map.insert(id.to_string(), e);
                }
            }
        }
        by_variant.push(map);
    }

    let heading = if variants.len() <= 1 {
        "Utterances"
    } else {
        "Side-by-Side Utterances"
    };
    let _ = write!(
        html,
        "<h2>{heading}</h2><table><thead><tr><th>Utterance</th>"
    );
    for vr in variants {
        let name = esc_html(
            vr.get("variant_name")
                .and_then(Value::as_str)
                .unwrap_or("—"),
        );
        let _ = write!(html, "<th>{name}</th>");
    }
    html.push_str("</tr></thead><tbody>");
    for id in &ordered_ids {
        let txt = esc_html(texts.get(id).map_or("", String::as_str));
        let _ = write!(
            html,
            "<tr><td><code>{}</code><div class='ref'>{txt}</div></td>",
            esc_html(id)
        );
        for vmap in &by_variant {
            html.push_str(&render_cell_html(vmap.get(id).copied()));
        }
        html.push_str("</tr>");
    }
    html.push_str("</tbody></table>");
}

/// Render a standalone offline HTML report with embedded WAV audio players.
pub(crate) fn write_html_report(
    path: &Path,
    title: &str,
    winner_line: &str,
    results: &Value,
) -> Result<()> {
    let variants = results
        .get("variant_results")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);

    let mut html = String::with_capacity(16_384);
    let _ = write!(
        html,
        "<!doctype html><html lang='en'><head><meta charset='utf-8'><title>{}</title><style>\
        body{{font-family:system-ui,-apple-system,sans-serif;background:#0f172a;color:#e2e8f0;max-width:1280px;margin:24px auto;padding:0 16px}}\
        h1,h2{{color:#fff}} .banner{{background:#064e3b;border:1px solid #10b981;padding:12px 16px;border-radius:10px;margin:16px 0;font-weight:600;color:#d1fae5}}\
        table{{width:100%;border-collapse:collapse;margin:16px 0;font-size:13px}} th,td{{border-bottom:1px solid #334155;padding:10px;text-align:left;vertical-align:top}}\
        th{{color:#94a3b8;background:#1e293b}} audio{{height:30px;max-width:240px;margin:6px 0;display:block}}\
        .meta{{font-family:ui-monospace,monospace;font-size:12px}} .ref{{margin-top:4px;color:#cbd5e1;max-width:300px}}\
        .tx{{font-size:12px;margin-top:4px;line-height:1.4}} .j{{color:#94a3b8;font-family:ui-monospace,monospace;font-size:11px}}\
        del{{color:#f87171}} mark{{background:#78350f;color:#fde68a;padding:0 3px;border-radius:3px}} .err{{color:#f87171}}\
        </style></head><body><h1>{}</h1><div class='banner'>{}</div>",
        esc_html(title),
        esc_html(title),
        esc_html(winner_line)
    );
    write_summary_table(&mut html, variants);
    write_utterance_table(&mut html, variants);
    html.push_str("</body></html>");

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, html).with_context(|| format!("write HTML report {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;

    #[test]
    fn write_html_report_renders_single_variant_cleanly() {
        let tmp = TempDir::new().expect("tempdir");
        let out = tmp.path().join("single.html");
        let results = json!({
            "variant_results": [{
                "variant_name": "Piper (lessac)",
                "summary": {
                    "p50_tts_ttfb_ms": 110.0,
                    "p50_tts_audible_ttfb_ms": 140.0,
                    "avg_tts_rtf": 0.2,
                    "avg_wer": 0.01,
                    "tts_failure_rate": 0.0
                },
                "scenarios": [{
                    "tts_entries": [{
                        "entry_id": "plain-short-01",
                        "text": "Hello there.",
                        "wer": 0.0,
                        "audible_ttfb_ms": 140.0,
                        "rtf": 0.2,
                        "transcript": "Hello there."
                    }]
                }]
            }]
        });
        write_html_report(
            &out,
            "Piper (lessac) (Plain)",
            "Piper (lessac): Avg WER 1.0%",
            &results,
        )
        .expect("write report");
        let html = std::fs::read_to_string(&out).expect("read report");
        assert!(html.contains("<h2>Utterances</h2>"));
        assert!(!html.contains("Side-by-Side Utterances"));
        assert!(html.contains("Piper (lessac)"));
        assert!(html.contains("plain-short-01"));
    }
}
