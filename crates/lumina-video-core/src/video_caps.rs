#[cfg(target_os = "android")]
pub fn decodable(codecs: &[&'static str]) -> Result<Vec<&'static str>, String> {
    crate::android_video::use_context_for_players()?;
    let listed = crate::android_video::read_video_decoders()?;
    let mime = |codec: &str| match codec {
        "h264" => "video/avc",
        "hevc" => "video/hevc",
        "av1" => "video/av01",
        "vp8" => "video/x-vnd.on2.vp8",
        "vp9" => "video/x-vnd.on2.vp9",
        _ => "",
    };
    Ok(codecs
        .iter()
        .copied()
        .filter(|c| listed.lines().any(|l| l == mime(c)))
        .collect())
}

#[cfg(target_os = "ios")]
pub fn decodable(codecs: &[&'static str]) -> Result<Vec<&'static str>, String> {
    use objc2_video_toolbox::VTIsHardwareDecodeSupported;
    let fourcc = |name: &[u8; 4]| u32::from_be_bytes(*name);
    Ok(codecs
        .iter()
        .copied()
        .filter(|c| {
            let kind = match *c {
                "h264" => return true,
                "hevc" => fourcc(b"hvc1"),
                "av1" => fourcc(b"av01"),
                _ => return false,
            };
            // SAFETY: the call takes a plain codec code and only reads system tables.
            unsafe { VTIsHardwareDecodeSupported(kind) }
        })
        .collect())
}
