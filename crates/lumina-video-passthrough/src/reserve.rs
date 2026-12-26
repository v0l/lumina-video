use std::time::{Duration, Instant};

use zbus::blocking::{connection, Connection};
use zbus::fdo::RequestNameFlags;

const INTERFACE: &str = "org.freedesktop.ReserveDevice1";
const PRIORITY: i32 = 0;
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

struct Holder {
    card: u32,
}

#[zbus::interface(name = "org.freedesktop.ReserveDevice1")]
impl Holder {
    fn request_release(&self, _priority: i32) -> bool {
        false
    }

    #[zbus(property)]
    fn priority(&self) -> i32 {
        PRIORITY
    }

    #[zbus(property)]
    fn application_name(&self) -> String {
        "lumina-video".into()
    }

    #[zbus(property)]
    fn application_device_name(&self) -> String {
        format!("hw:{}", self.card)
    }
}

pub struct CardReservation {
    connection: Connection,
    name: String,
    taken_from_another: bool,
}

impl CardReservation {
    pub fn acquire(card: u32) -> Result<Self, String> {
        let builder = connection::Builder::session().map_err(|e| e.to_string())?;
        Self::acquire_on(builder, card)
    }

    pub fn acquire_at(address: &str, card: u32) -> Result<Self, String> {
        let builder = connection::Builder::address(address).map_err(|e| e.to_string())?;
        Self::acquire_on(builder, card)
    }

    fn acquire_on(builder: connection::Builder<'_>, card: u32) -> Result<Self, String> {
        let name = format!("{INTERFACE}.Audio{card}");
        let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");
        let fail = |e: zbus::Error| format!("sound card {card} could not be reserved: {e}");
        let connection = builder
            .method_timeout(REPLY_TIMEOUT)
            .serve_at(path.as_str(), Holder { card })
            .map_err(fail)?
            .build()
            .map_err(fail)?;
        let request = |flags| connection.request_name_with_flags(name.as_str(), flags);
        let taken_from_another = match request(RequestNameFlags::DoNotQueue.into()) {
            Ok(_) => false,
            Err(zbus::Error::NameTaken) => {
                let released: bool = connection
                    .call_method(
                        Some(name.as_str()),
                        path.as_str(),
                        Some(INTERFACE),
                        "RequestRelease",
                        &(PRIORITY,),
                    )
                    .and_then(|reply| reply.body().deserialize())
                    .map_err(fail)?;
                if !released {
                    return Err(format!(
                        "sound card {card} is held by another program that will not release it"
                    ));
                }
                let asked = Instant::now();
                loop {
                    match request(RequestNameFlags::DoNotQueue | RequestNameFlags::ReplaceExisting)
                    {
                        Ok(_) => break,
                        Err(zbus::Error::NameTaken) if asked.elapsed() < REPLY_TIMEOUT => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(e) => return Err(fail(e)),
                    }
                }
                true
            }
            Err(e) => return Err(fail(e)),
        };
        Ok(Self {
            connection,
            name,
            taken_from_another,
        })
    }

    pub fn taken_from_another(&self) -> bool {
        self.taken_from_another
    }
}

impl Drop for CardReservation {
    fn drop(&mut self) {
        if let Err(e) = self.connection.release_name(self.name.as_str()) {
            tracing::warn!("sound card reservation {} not released: {e}", self.name);
        }
    }
}
