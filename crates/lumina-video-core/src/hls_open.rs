use base64::Engine;

use crate::media_info::{attribute, parse_attributes, Variant};

const MASTER_MIME: &str = "application/vnd.apple.mpegurl";

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedHls {
    pub url: String,
    pub variants_in_master: usize,
    pub variants_kept: usize,
    pub master_fetch_ms: f64,
}

fn data_url(body: &str) -> String {
    let mut padded = body.to_string();
    while padded.len().is_multiple_of(3) {
        padded.push('\n');
    }
    format!(
        "data:{MASTER_MIME};base64,{}#.m3u8",
        base64::engine::general_purpose::STANDARD.encode(padded)
    )
}

fn resolved(base: &url::Url, uri: &str) -> String {
    base.join(uri)
        .map(String::from)
        .unwrap_or_else(|_| uri.to_string())
}

fn variant_height(line: &str) -> Option<u32> {
    let attrs = parse_attributes(line.trim().strip_prefix("#EXT-X-STREAM-INF:")?);
    attribute(&attrs, "RESOLUTION")?
        .split_once('x')?
        .1
        .parse()
        .ok()
}

fn choose(heights: &[Option<u32>], wanted: u32) -> Option<usize> {
    if heights.iter().any(Option::is_none) {
        return None;
    }
    let at_least = heights
        .iter()
        .enumerate()
        .filter_map(|(i, h)| h.filter(|h| *h >= wanted).map(|h| (h, i)))
        .min();
    at_least
        .or_else(|| {
            heights
                .iter()
                .enumerate()
                .filter_map(|(i, h)| h.map(|h| (h, i)))
                .max()
        })
        .map(|(_, i)| i)
}

pub fn rewrite_master(
    base_url: &str,
    body: &str,
    wanted_height: Option<u32>,
) -> Option<(String, usize, usize)> {
    rewrite_master_keeping(base_url, body, |lines| {
        let heights: Vec<Option<u32>> = lines.iter().map(|l| variant_height(l)).collect();
        choose(&heights, wanted_height?)
    })
}

fn is_variant(line: &str, variant: &Variant) -> bool {
    let Some(attrs) = line.trim().strip_prefix("#EXT-X-STREAM-INF:") else {
        return false;
    };
    let bitrate = attribute(&parse_attributes(attrs), "BANDWIDTH").and_then(|b| b.parse().ok());
    let height = variant_height(line);
    bitrate == Some(variant.bitrate) && (height.is_none() || height == variant.height)
}

fn master_body(url: &str) -> Result<(String, String), String> {
    let Some(encoded) = url
        .strip_prefix("data:")
        .and_then(|rest| rest.split_once(";base64,"))
        .map(|(_, body)| body.split('#').next().unwrap_or(body))
    else {
        return crate::network::fetch_text(url).map(|body| (url.to_string(), body));
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|e| format!("the kept master cannot be read: {e}"))?;
    Ok((
        "http://localhost/".to_string(),
        String::from_utf8_lossy(&bytes).into_owned(),
    ))
}

pub fn one_variant(url: &str, variant: &Variant) -> Result<String, String> {
    let (base, body) = master_body(url)?;
    let mut found = false;
    let rewritten = rewrite_master_keeping(&base, &body, |lines| {
        let at = lines.iter().position(|l| is_variant(l, variant));
        found = at.is_some();
        at
    });
    match rewritten {
        Some((body, _, _)) if found => Ok(data_url(&body)),
        _ => Err(format!(
            "the master has no variant with {} bit/s and {:?} lines",
            variant.bitrate, variant.height
        )),
    }
}

fn rewrite_master_keeping(
    base_url: &str,
    body: &str,
    pick: impl FnOnce(&[&str]) -> Option<usize>,
) -> Option<(String, usize, usize)> {
    let base = url::Url::parse(base_url).ok()?;
    let lines: Vec<&str> = body.lines().collect();
    let streams: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.trim().starts_with("#EXT-X-STREAM-INF:"))
        .map(|(i, _)| i)
        .collect();
    if streams.is_empty() {
        return None;
    }
    let stream_lines: Vec<&str> = streams
        .iter()
        .filter_map(|&i| lines.get(i).copied())
        .collect();
    let keep = pick(&stream_lines);
    let kept_line = keep.and_then(|k| streams.get(k).copied());
    let kept_groups: Vec<(String, String)> = kept_line
        .and_then(|i| lines.get(i))
        .map(|l| {
            parse_attributes(l.trim().strip_prefix("#EXT-X-STREAM-INF:").unwrap_or(""))
                .into_iter()
                .filter(|(k, _)| matches!(k.as_str(), "AUDIO" | "SUBTITLES" | "VIDEO"))
                .collect()
        })
        .unwrap_or_default();

    let mut out = Vec::with_capacity(lines.len());
    let mut kept = 0usize;
    let mut i = 0usize;
    while let Some(line) = lines.get(i) {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-STREAM-INF:") {
            let uri_at = (i + 1..lines.len()).find(|&j| {
                lines
                    .get(j)
                    .is_some_and(|l| !l.trim().is_empty() && !l.trim().starts_with('#'))
            });
            let wanted_here = kept_line.is_none_or(|k| k == i);
            if wanted_here {
                out.push((*line).to_string());
                if let Some(uri) = uri_at.and_then(|j| lines.get(j)) {
                    out.push(resolved(&base, uri.trim()));
                    kept += 1;
                }
            }
            i = uri_at.map_or(i + 1, |j| j + 1);
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("#EXT-X-MEDIA:") {
            let attrs = parse_attributes(rest);
            let group = attribute(&attrs, "GROUP-ID").unwrap_or("");
            let kind = attribute(&attrs, "TYPE").unwrap_or("");
            let wanted_here = kept_line.is_none()
                || kept_groups
                    .iter()
                    .any(|(k, v)| k.eq_ignore_ascii_case(kind) && v == group);
            if wanted_here {
                match attribute(&attrs, "URI") {
                    Some(uri) => out.push(line.replace(
                        &format!("URI=\"{uri}\""),
                        &format!("URI=\"{}\"", resolved(&base, uri)),
                    )),
                    None => out.push((*line).to_string()),
                }
            }
            i += 1;
            continue;
        }
        out.push((*line).to_string());
        i += 1;
    }
    Some((out.join("\n") + "\n", streams.len(), kept))
}

pub fn target_duration_secs(body: &str) -> Option<f64> {
    body.lines()
        .find_map(|l| l.trim().strip_prefix("#EXT-X-TARGETDURATION:"))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|t| *t > 0.0)
}

pub fn live_target_duration_secs(url: &str) -> Option<f64> {
    if !url.starts_with("http") || !crate::media_info::is_adaptive_url(url) {
        return None;
    }
    let mut body = crate::network::fetch_text(url).ok()?;
    let mut base = url::Url::parse(url).ok()?;
    for _ in 0..2 {
        if let Some(t) = target_duration_secs(&body) {
            return Some(t);
        }
        let variant = body
            .lines()
            .skip_while(|l| !l.starts_with("#EXT-X-STREAM-INF"))
            .skip(1)
            .find(|l| !l.trim().is_empty() && !l.starts_with('#'))?
            .trim()
            .to_string();
        let next = base.join(&variant).ok()?;
        body = crate::network::fetch_text(next.as_str()).ok()?;
        base = next;
    }
    target_duration_secs(&body)
}

pub fn resolve(url: &str, wanted_height: Option<u32>) -> Option<ResolvedHls> {
    if !crate::media_info::is_adaptive_url(url) || !url.starts_with("http") {
        return None;
    }
    if url
        .to_ascii_lowercase()
        .split(['?', '#'])
        .next()?
        .ends_with(".mpd")
    {
        return None;
    }
    let started = std::time::Instant::now();
    let body = crate::network::fetch_text(url).ok()?;
    let master_fetch_ms = started.elapsed().as_secs_f64() * 1000.0;
    let (rewritten, total, kept) = rewrite_master(url, &body, wanted_height)?;
    Some(ResolvedHls {
        url: data_url(&rewritten),
        variants_in_master: total,
        variants_kept: kept,
        master_fetch_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MASTER: &str = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"en\",DEFAULT=YES,URI=\"au/en.m3u8\"\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"b\",NAME=\"xx\",URI=\"au/xx.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=100,RESOLUTION=256x144,AUDIO=\"a\"\nv/144.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=900,RESOLUTION=854x480,AUDIO=\"a\"\nv/480.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000,RESOLUTION=1920x1080,AUDIO=\"b\"\nv/1080.m3u8\n";

    #[test]
    fn no_wanted_height_keeps_every_variant_with_absolute_uris() {
        let (out, total, kept) = rewrite_master("http://h/x/master.m3u8", MASTER, None).unwrap();
        assert_eq!((total, kept), (3, 3));
        assert!(out.contains("http://h/x/v/1080.m3u8"));
        assert!(out.contains("URI=\"http://h/x/au/xx.m3u8\""));
    }

    #[test]
    fn a_wanted_height_keeps_the_smallest_variant_that_reaches_it_and_its_audio() {
        let (out, total, kept) =
            rewrite_master("http://h/x/master.m3u8", MASTER, Some(450)).unwrap();
        assert_eq!((total, kept), (3, 1));
        assert!(out.contains("http://h/x/v/480.m3u8"));
        assert!(!out.contains("144.m3u8") && !out.contains("1080.m3u8"));
        assert!(out.contains("au/en.m3u8") && !out.contains("xx.m3u8"));
    }

    #[test]
    fn a_height_above_every_variant_takes_the_tallest() {
        let (out, _, kept) = rewrite_master("http://h/m.m3u8", MASTER, Some(4000)).unwrap();
        assert_eq!(kept, 1);
        assert!(out.contains("1080.m3u8"));
    }

    #[test]
    fn variants_without_a_resolution_fall_back_to_the_whole_master() {
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nb.m3u8\n";
        let (_, total, kept) = rewrite_master("http://h/m.m3u8", body, Some(480)).unwrap();
        assert_eq!((total, kept), (2, 2));
    }

    #[test]
    fn one_variant_of_a_kept_master_keeps_only_that_address() {
        let body = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=9,RESOLUTION=2x1080\nhttp://h/a.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=5,RESOLUTION=2x720\nhttp://h/b.m3u8\n";
        let wanted = |bitrate, height| Variant {
            index: 0,
            bitrate,
            width: None,
            height: Some(height),
            codecs: None,
            uri: None,
        };
        let one = one_variant(&data_url(body), &wanted(5, 720)).unwrap();
        let (_, kept) = master_body(&one).unwrap();
        assert!(kept.contains("http://h/b.m3u8") && !kept.contains("a.m3u8"));
        assert!(one_variant(&data_url(body), &wanted(7, 720)).is_err());
    }

    #[test]
    fn the_target_duration_is_read_from_a_media_playlist() {
        let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\na.ts\n";
        assert_eq!(target_duration_secs(body), Some(6.0));
        assert_eq!(target_duration_secs("#EXTM3U\n"), None);
    }

    #[test]
    fn a_media_playlist_is_not_rewritten() {
        assert!(rewrite_master("http://h/m.m3u8", "#EXTM3U\n#EXTINF:2,\ns.ts\n", None).is_none());
    }
}
