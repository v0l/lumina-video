use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use alsa::ctl::{Ctl, DeviceIter, ElemId, ElemIface, ElemType, ElemValue};
use lumina_video_core::audio_passthrough::{
    hdmi_route, spdif_route, BitstreamDevice, Carrier, Eld, PassthroughRoute, PassthroughSink,
    SinkError,
};
use pulseaudio::protocol::SinkInfo;

use crate::{AlsaPassthroughSink, CardReservation};

const RETURN_TIMEOUT: Duration = Duration::from_secs(2);
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultOutput {
    pub name: String,
    pub card: Option<u32>,
    pub device: Option<u32>,
    pub profile: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HdmiPort {
    pub card: u32,
    pub device: u32,
    pub eld: Option<Eld>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub card: u32,
    pub pcm: Option<u32>,
    pub alsa: String,
    pub route: PassthroughRoute,
}

pub fn choose_output(
    default: Result<Option<DefaultOutput>, String>,
    ports: &[HdmiPort],
) -> Result<Target, String> {
    let hdmi = |port: &HdmiPort, eld: &Eld| {
        let index = ports
            .iter()
            .filter(|p| p.card == port.card && p.device < port.device)
            .count();
        let alsa = format!("hdmi:CARD={},DEV={index}", port.card);
        let name = format!("{} ({alsa})", eld.monitor_name);
        Target {
            card: port.card,
            pcm: Some(port.device),
            route: hdmi_route(&name, "the ALSA ELD control", eld),
            alsa,
        }
    };
    let Some(output) = default? else {
        return ports
            .iter()
            .find_map(|p| p.eld.as_ref().map(|eld| hdmi(p, eld)))
            .ok_or_else(|| "no HDMI port has a display with audio".into());
    };
    let Some(card) = output.card else {
        return Err(format!(
            "the default output {} is not a sound card of this machine",
            output.name
        ));
    };
    if output.profile.contains("iec958") {
        let alsa = format!("iec958:CARD={card}");
        return Ok(Target {
            card,
            pcm: output.device,
            route: spdif_route(&format!("{} ({alsa})", output.name)),
            alsa,
        });
    }
    ports
        .iter()
        .filter(|p| p.card == card && Some(p.device) == output.device)
        .find_map(|p| p.eld.as_ref().map(|eld| hdmi(p, eld)))
        .ok_or_else(|| {
            format!(
                "the default output {} is not an HDMI or S/PDIF output with a display or receiver",
                output.name
            )
        })
}

pub fn default_output(sink: &SinkInfo) -> DefaultOutput {
    let prop = |key: &str| {
        let key = std::ffi::CString::new(key).ok()?;
        let bytes = sink.props.get_bytes(key.as_c_str())?;
        let text = String::from_utf8_lossy(bytes);
        Some(text.trim_end_matches('\0').to_string())
    };
    let number = |key: &str| prop(key).and_then(|v| v.parse::<u32>().ok());
    let path_device = || {
        prop("api.alsa.path").and_then(|path| path.rsplit_once(',').and_then(|p| p.1.parse().ok()))
    };
    let name = sink.name.to_string_lossy().into_owned();
    DefaultOutput {
        card: number("alsa.card").or_else(|| number("api.alsa.card")),
        device: number("alsa.device").or_else(path_device),
        profile: prop("device.profile.name").unwrap_or_else(|| name.clone()),
        name,
    }
}

#[derive(Clone, Default)]
struct SoundServer(Arc<Mutex<Option<pulseaudio::Client>>>);

impl SoundServer {
    fn default_output(&self) -> Result<Option<DefaultOutput>, String> {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(Ok(read)) = held.as_ref().map(ask_default_output) {
            return Ok(Some(read));
        }
        *held = pulseaudio::Client::from_env(c"lumina-video").ok();
        held.as_ref().map(ask_default_output).transpose()
    }
}

fn ask_default_output(client: &pulseaudio::Client) -> Result<DefaultOutput, String> {
    futures::executor::block_on(async {
        let server = client
            .server_info()
            .await
            .map_err(|e| format!("the sound server did not answer: {e}"))?;
        let name = server
            .default_sink_name
            .ok_or("the sound server has no default output")?;
        let sink = client
            .sink_info_by_name(name)
            .await
            .map_err(|e| format!("the sound server did not describe its default output: {e}"))?;
        Ok(default_output(&sink))
    })
}

fn read_card_ports(card: u32) -> Result<Vec<HdmiPort>, alsa::Error> {
    let ctl = Ctl::new(&format!("hw:{card}"), false)?;
    let mut ports = Vec::new();
    for device in DeviceIter::new(&ctl) {
        let Ok(device) = u32::try_from(device) else {
            continue;
        };
        let mut id = ElemId::new(ElemIface::PCM);
        id.set_device(device);
        id.set_name(c"ELD");
        let mut value = ElemValue::new(ElemType::Bytes)?;
        value.set_id(&id);
        if ctl.elem_read(&mut value).is_err() {
            continue;
        }
        ports.push(HdmiPort {
            card,
            device,
            eld: value.get_bytes().and_then(Eld::parse_binary),
        });
    }
    Ok(ports)
}

pub fn read_hdmi_ports() -> Vec<HdmiPort> {
    let mut ports = Vec::new();
    for card in alsa::card::Iter::new().flatten() {
        let Ok(index) = u32::try_from(card.get_index()) else {
            continue;
        };
        match read_card_ports(index) {
            Ok(found) => ports.extend(found),
            Err(e) => tracing::warn!("sound card {index}: its HDMI ports were not read: {e}"),
        }
    }
    ports
}

#[derive(Debug, Clone, Default)]
pub struct HeldTarget(Arc<Mutex<Weak<Target>>>);

impl HeldTarget {
    pub fn hold(&self, target: Target) -> Arc<Target> {
        let target = Arc::new(target);
        *self.slot() = Arc::downgrade(&target);
        target
    }

    pub fn or_read(&self, read: impl FnOnce() -> Result<Target, String>) -> Result<Target, String> {
        let held = self.slot().upgrade();
        match held {
            Some(target) => Ok(Target::clone(&target)),
            None => read(),
        }
    }

    fn slot(&self) -> MutexGuard<'_, Weak<Target>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Default)]
pub struct AlsaBitstream {
    lip_sync_offset: Duration,
    held: HeldTarget,
    server: SoundServer,
}

impl AlsaBitstream {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_lip_sync_offset(mut self, offset: Duration) -> Self {
        self.lip_sync_offset = offset;
        self
    }

    pub fn target(&self) -> Result<Target, String> {
        self.held
            .or_read(|| choose_output(self.server.default_output(), &read_hdmi_ports()))
    }
}

impl BitstreamDevice for AlsaBitstream {
    fn route(&self) -> PassthroughRoute {
        match self.target() {
            Ok(target) => target.route,
            Err(why) => PassthroughRoute::unavailable("this machine's output", &why),
        }
    }

    fn sink(&self) -> Result<Box<dyn PassthroughSink>, SinkError> {
        let target = self.target().map_err(SinkError::Open)?;
        let reservation = match CardReservation::acquire(target.card) {
            Ok(held) => {
                tracing::info!(
                    "bitstream output {} ({}), card {} reserved, taken from another program: {}",
                    target.alsa,
                    target.route.name,
                    target.card,
                    held.taken_from_another()
                );
                Some(held)
            }
            Err(why) => {
                tracing::warn!("opening {} without a reservation: {why}", target.alsa);
                None
            }
        };
        Ok(Box::new(ReservedSink {
            sink: AlsaPassthroughSink::new(target.alsa.clone()),
            target: self.held.hold(target),
            server: self.server.clone(),
            reservation,
        }))
    }

    fn lip_sync_offset(&self) -> Duration {
        self.lip_sync_offset
    }
}

struct ReservedSink {
    sink: AlsaPassthroughSink,
    target: Arc<Target>,
    server: SoundServer,
    reservation: Option<CardReservation>,
}

impl PassthroughSink for ReservedSink {
    fn open(&mut self, carrier: Carrier) -> Result<(), SinkError> {
        let asked = Instant::now();
        loop {
            match self.sink.open(carrier) {
                Err(SinkError::Open(why))
                    if why.contains("busy") && asked.elapsed() < BUSY_TIMEOUT =>
                {
                    std::thread::sleep(RETRY);
                }
                result => return result,
            }
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), SinkError> {
        self.sink.write(bytes)
    }

    fn delay(&self) -> Option<Duration> {
        self.sink.delay()
    }

    fn close(&mut self) {
        self.sink.close();
    }
}

impl Drop for ReservedSink {
    fn drop(&mut self) {
        self.sink.close();
        let Some(reservation) = self.reservation.take() else {
            return;
        };
        let returns = reservation.taken_from_another();
        drop(reservation);
        let released = Instant::now();
        while returns
            && released.elapsed() < RETURN_TIMEOUT
            && !matches!(self.server.default_output(), Ok(Some(o)) if o.card == Some(self.target.card))
        {
            std::thread::sleep(RETRY);
        }
    }
}
