const WANTED_HEIGHT: &str = "#height=";

pub const PLAYLIST_PUBLISH_LATEST_TARGETS: f64 = 1.5;
pub const PLAYLIST_RELOAD_WAIT_TARGETS: f64 = 1.0;

pub fn stall_bound(target_duration_secs: Option<f64>) -> Option<std::time::Duration> {
    target_duration_secs
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| {
            std::time::Duration::from_secs_f64(
                t * (PLAYLIST_PUBLISH_LATEST_TARGETS + PLAYLIST_RELOAD_WAIT_TARGETS),
            )
        })
}

pub fn with_wanted_height(url: &str, height: Option<u32>) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let playlist = url.starts_with("http") && path.to_ascii_lowercase().ends_with(".m3u8");
    match height {
        Some(height) if playlist => {
            format!("{url}{WANTED_HEIGHT}{height}")
        }
        _ => url.to_string(),
    }
}

const JOIN_AT: &str = "#from=";

pub fn with_join(url: &str, sequence: Option<u64>) -> String {
    match sequence {
        Some(sequence) => format!("{url}{JOIN_AT}{sequence}"),
        None => url.to_string(),
    }
}

pub fn split_join(url: &str) -> (&str, Option<u64>) {
    match url.rsplit_once(JOIN_AT) {
        Some((url, sequence)) => match sequence.parse() {
            Ok(sequence) => (url, Some(sequence)),
            Err(_) => (url, None),
        },
        None => (url, None),
    }
}

pub fn split_wanted_height(url: &str) -> (&str, Option<u32>) {
    match url.rsplit_once(WANTED_HEIGHT) {
        Some((url, height)) => match height.parse() {
            Ok(height) => (url, Some(height)),
            Err(_) => (url, None),
        },
        None => (url, None),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wanted_height_travels_with_a_playlist_address_only() {
        let tagged = with_wanted_height("http://h/m.m3u8?a=1", Some(480));
        assert_eq!(
            split_wanted_height(&tagged),
            ("http://h/m.m3u8?a=1", Some(480))
        );
        assert!(crate::media_info::is_adaptive_url(&tagged));
        for url in ["/tmp/a.m3u8", "http://h/a.mp4", "http://h/a.mpd"] {
            assert_eq!(with_wanted_height(url, Some(480)), url);
        }
        assert_eq!(
            split_wanted_height("http://h/m.m3u8"),
            ("http://h/m.m3u8", None)
        );
    }

    #[test]
    fn the_target_duration_is_read_from_a_media_playlist() {
        let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\na.ts\n";
        assert_eq!(target_duration_secs(body), Some(6.0));
        assert_eq!(target_duration_secs("#EXTM3U\n"), None);
    }
}
