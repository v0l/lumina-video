#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use lumina_video_core::audio_passthrough::{BitstreamOutput, Carrier, PassthroughSink};
    use lumina_video_core::audio_policy::OutputPreference;
    use lumina_video_core::play_report::{check, plan};
    use lumina_video_core::report::{CheckOptions, ProbeOptions};
    use lumina_video_passthrough::{
        read_hdmi_ports, AlsaBitstream, AlsaPassthroughSink, CardReservation,
    };

    const USAGE: &str = "usage: passthrough_play <media> [seconds, 0 plans only] [passthrough|pcm|auto]\n       passthrough_play --open-card <card> <alsa device>";

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let mut args = std::env::args().skip(1).peekable();
    if args.next_if(|a| a == "--open-card").is_some() {
        let card = args.next().ok_or(USAGE)?.parse()?;
        let device = args.next().ok_or(USAGE)?;
        let held = CardReservation::acquire(card)?;
        println!(
            "card {card} reserved, taken from another program: {}",
            held.taken_from_another()
        );
        let mut sink = AlsaPassthroughSink::new(device);
        let carrier = Carrier {
            sample_rate: 192_000,
            channels: 8,
        };
        let asked = std::time::Instant::now();
        let opened = loop {
            match sink.open(carrier) {
                Err(e) if asked.elapsed().as_secs() < 2 && e.to_string().contains("busy") => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                result => break result,
            }
        };
        println!(
            "{:?} {carrier:?} after {} ms: {opened:?}, nothing written",
            sink.opened_device(),
            asked.elapsed().as_millis()
        );
        sink.close();
        return Ok(opened?);
    }
    let media = args.next().filter(|a| !a.starts_with('-')).ok_or(USAGE)?;
    let seconds: f64 = args.next().map(|s| s.parse()).transpose()?.unwrap_or(10.0);
    let preference = match args.next().as_deref() {
        Some("pcm") => OutputPreference::PreferPcm,
        Some("auto") => OutputPreference::Auto,
        _ => OutputPreference::PreferPassthrough,
    };
    for port in read_hdmi_ports() {
        println!(
            "card {} PCM {}: {}",
            port.card,
            port.device,
            port.eld.map_or("no display".into(), |e| format!(
                "{} takes {}",
                e.monitor_name,
                e.accepts_summary()
            ))
        );
    }
    let device = AlsaBitstream::new();
    match device.target() {
        Ok(target) => println!("output {} {}", target.alsa, target.route.name),
        Err(why) => println!("no bitstream output: {why}"),
    }
    let probe = ProbeOptions {
        preference,
        bitstream: Some(BitstreamOutput::new(device)),
        ..Default::default()
    };
    println!("{}", plan(&media, &probe, None, None)?.report.json["plan"]);
    if seconds <= 0.0 {
        return Ok(());
    }
    let options = CheckOptions {
        probe,
        seconds,
        null_audio: false,
        software: false,
        hardware: false,
        pause_for: None,
        prepared: false,
        switch_audio: None,
        rewind_after: None,
        rewind_to: None,
        speed: None,
    };
    println!("{}", check(&media, &options, None, None)?.json);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {}
