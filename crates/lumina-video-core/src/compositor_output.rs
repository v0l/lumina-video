use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};
use wayland_protocols::wp::color_management::v1::client::{
    wp_color_management_output_v1::{self, WpColorManagementOutputV1},
    wp_color_manager_v1::{self, TransferFunction, WpColorManagerV1},
    wp_image_description_info_v1::{self, WpImageDescriptionInfoV1},
    wp_image_description_v1::{self, WpImageDescriptionV1},
};

use crate::display_probe::{OutputMode, OutputNow};

const WL_OUTPUT_NAME_SINCE: u32 = 4;
const READ_ROUNDTRIPS: usize = 4;

#[derive(Default)]
struct Entry {
    name: Option<String>,
    transfer: Option<WEnum<TransferFunction>>,
    max_nits: Option<u32>,
    reference_nits: Option<u32>,
    done: bool,
    failed: Option<String>,
}

#[derive(Default)]
struct State {
    outputs: Vec<Entry>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let (wl_output::Event::Name { name }, Some(entry)) =
            (event, state.outputs.get_mut(*index))
        {
            entry.name = Some(name);
        }
    }
}

impl Dispatch<WpColorManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpColorManagerV1,
        _: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpColorManagementOutputV1, usize> for State {
    fn event(
        _: &mut Self,
        _: &WpColorManagementOutputV1,
        _: wp_color_management_output_v1::Event,
        _: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpImageDescriptionV1, usize> for State {
    fn event(
        state: &mut Self,
        description: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        index: &usize,
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        match event {
            wp_image_description_v1::Event::Failed { msg, .. } => {
                if let Some(entry) = state.outputs.get_mut(*index) {
                    entry.failed = Some(msg);
                    entry.done = true;
                }
            }
            _ => {
                description.get_information(queue, *index);
            }
        }
    }
}

impl Dispatch<WpImageDescriptionInfoV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(*index) else {
            return;
        };
        match event {
            wp_image_description_info_v1::Event::TfNamed { tf } => entry.transfer = Some(tf),
            wp_image_description_info_v1::Event::Luminances {
                max_lum,
                reference_lum,
                ..
            } => {
                entry.max_nits = Some(max_lum);
                entry.reference_nits = Some(reference_lum);
            }
            wp_image_description_info_v1::Event::Done => entry.done = true,
            _ => {}
        }
    }
}

fn mode_of(transfer: &WEnum<TransferFunction>) -> (OutputMode, String) {
    match transfer {
        WEnum::Value(TransferFunction::St2084Pq) => (OutputMode::Pq, "PQ".into()),
        WEnum::Value(TransferFunction::Hlg) => (OutputMode::Hlg, "HLG".into()),
        WEnum::Value(TransferFunction::Srgb) => (OutputMode::Sdr, "sRGB".into()),
        WEnum::Value(TransferFunction::Gamma22) => (OutputMode::Sdr, "gamma 2.2".into()),
        WEnum::Value(TransferFunction::Bt1886) => (OutputMode::Sdr, "BT.1886".into()),
        WEnum::Value(other) => (OutputMode::Sdr, format!("transfer {}", u32::from(*other))),
        WEnum::Unknown(n) => (OutputMode::Sdr, format!("transfer {n}")),
    }
}

pub fn read_outputs() -> Result<Vec<OutputNow>, String> {
    let connection =
        Connection::connect_to_env().map_err(|e| format!("no Wayland compositor: {e}"))?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)
        .map_err(|e| format!("the Wayland registry was not read: {e}"))?;
    let handle = queue.handle();
    let manager: WpColorManagerV1 = globals
        .bind(&handle, 1..=1, ())
        .map_err(|e| format!("the compositor has no colour management protocol: {e}"))?;
    let outputs: Vec<(u32, u32)> = globals.contents().with_list(|list| {
        list.iter()
            .filter(|g| g.interface == "wl_output")
            .map(|g| (g.name, g.version))
            .collect()
    });
    let mut state = State::default();
    let mut held = Vec::new();
    for (index, (name, version)) in outputs.iter().enumerate() {
        state.outputs.push(Entry::default());
        let output: wl_output::WlOutput = globals.registry().bind(
            *name,
            (*version).min(WL_OUTPUT_NAME_SINCE),
            &handle,
            index,
        );
        let colour = manager.get_output(&output, &handle, index);
        let description = colour.get_image_description(&handle, index);
        held.push((output, colour, description));
    }
    for _ in 0..READ_ROUNDTRIPS {
        queue
            .roundtrip(&mut state)
            .map_err(|e| format!("the compositor stopped answering: {e}"))?;
        if state.outputs.iter().all(|o| o.done) {
            break;
        }
    }
    drop(held);
    state
        .outputs
        .into_iter()
        .map(|entry| {
            let label = entry.name.clone().unwrap_or_else(|| "an output".into());
            if let Some(why) = entry.failed {
                return Err(format!("{label} gave no image description: {why}"));
            }
            let transfer = entry
                .transfer
                .ok_or_else(|| format!("{label} did not name its transfer function"))?;
            let (mode, transfer) = mode_of(&transfer);
            Ok(OutputNow {
                name: entry.name,
                mode,
                transfer,
                max_nits: entry.max_nits,
                reference_nits: entry.reference_nits,
            })
        })
        .collect()
}
