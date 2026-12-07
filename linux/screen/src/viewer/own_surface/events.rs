//! What the compositor says on the own surface's queue, gathered into [`Events`] while GTK reads.

use super::*;

impl Dispatch<WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Nothing these send needs an answer.
macro_rules! quiet {
    ($($interface:ty),*) => {$(
        impl Dispatch<$interface, ()> for Events {
            fn event(_: &mut Self, _: &$interface, _: <$interface as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
quiet!(
    WlCompositor,
    WlSubcompositor,
    WlSubsurface,
    WlSurface,
    WlRegion,
    WpViewporter,
    WpViewport,
    ZwpLinuxDmabufV1,
    WpPresentation,
    WlShm,
    WlShmPool,
    WpColorManagementSurfaceV1,
    WpImageDescriptionCreatorParamsV1
);

impl Dispatch<WpColorManagerV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WpColorManagerV1,
        event: wp_color_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_color_manager_v1::Event::SupportedTfNamed { tf: WEnum::Value(TransferFunction::St2084Pq) } => {
                events.pq_offered = true;
            }
            wp_color_manager_v1::Event::SupportedFeature { feature: WEnum::Value(Feature::Parametric) } => {
                events.parametric_offered = true;
            }
            wp_color_manager_v1::Event::SupportedFeature {
                feature: WEnum::Value(Feature::SetLuminances),
            } => {
                events.luminances_offered = true;
            }
            wp_color_manager_v1::Event::SupportedFeature {
                feature: WEnum::Value(Feature::SetMasteringDisplayPrimaries),
            } => events.mastering_offered = true,
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionV1, Described> for Events {
    fn event(
        events: &mut Self,
        description: &WpImageDescriptionV1,
        event: wp_image_description_v1::Event,
        described: &Described,
        _: &Connection,
        handle: &QueueHandle<Self>,
    ) {
        let ready = matches!(
            event,
            wp_image_description_v1::Event::Ready { .. } | wp_image_description_v1::Event::Ready2 { .. }
        );
        let failed = matches!(event, wp_image_description_v1::Event::Failed { .. });
        match described {
            Described::Pq(key) if ready => {
                events.ready.insert(*key);
            }
            Described::Pq(key) if failed => {
                events.notes.push("own surface: the compositor refused the HDR description".to_owned());
                events.failed.insert(*key);
            }
            Described::Preferred if ready => {
                description.get_information(handle, ());
                description.destroy();
            }
            Described::Preferred if failed => description.destroy(),
            _ => {}
        }
    }
}

impl Dispatch<WpImageDescriptionInfoV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WpImageDescriptionInfoV1,
        event: wp_image_description_info_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            // What the screen itself reaches, which is what a picture for it should stay within.
            wp_image_description_info_v1::Event::TargetLuminance { max_lum, .. } => {
                events.reading_peak = Some(max_lum);
            }
            wp_image_description_info_v1::Event::Luminances { max_lum, .. } => {
                events.reading_peak = events.reading_peak.or(Some(max_lum));
            }
            wp_image_description_info_v1::Event::Done => {
                events.peak = events.reading_peak.take().filter(|peak| *peak > 0);
            }
            _ => {}
        }
    }
}

impl Dispatch<WpColorManagementSurfaceFeedbackV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WpColorManagementSurfaceFeedbackV1,
        event: wp_color_management_surface_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(
            event,
            wp_color_management_surface_feedback_v1::Event::PreferredChanged { .. }
                | wp_color_management_surface_feedback_v1::Event::PreferredChanged2 { .. }
        ) {
            events.preferred_changed = true;
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let reading = &mut events.feedback;
        match event {
            zwp_linux_dmabuf_feedback_v1::Event::FormatTable { fd, size } => reading.format_table(&fd, size),
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFormats { indices } => {
                reading.tranche_formats(&indices)
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheFlags { flags } => {
                let scanout = matches!(flags, WEnum::Value(flags) if flags.contains(TrancheFlags::Scanout));
                reading.tranche_scanout(scanout);
            }
            zwp_linux_dmabuf_feedback_v1::Event::TrancheDone => reading.tranche_done(),
            zwp_linux_dmabuf_feedback_v1::Event::Done => {
                let tranches = reading.done();
                let said = dmabuf_feedback::describe(&tranches, events.showing_format);
                if said != events.feedback_said {
                    events.notes.push(format!("own surface feedback: {said}"));
                    events.feedback_said = said;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, ()> for Events {
    fn event(
        events: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(retired) = events.holds.released(&buffer.id())
        {
            retired.destroy();
        }
    }
}

/// The compositor's answer to a buffer asked for with `create`. A refusal only sends that slot's
/// frames to GTK. `create_immed` would make a refusal a protocol error, which ends the connection
/// GTK shares with this: GNOME refuses NVIDIA's 10-bit frames in rows that way.
impl Dispatch<ZwpLinuxBufferParamsV1, BufferKey> for Events {
    fn event(
        events: &mut Self,
        params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        key: &BufferKey,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                let name = slot_name(key.0);
                events.notes.push(format!(
                    "own surface: the compositor made the buffer of {name} cut to {:?}",
                    key.1
                ));
                events.made.push((*key, buffer));
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                let refused = slot_name(key.0);
                events.notes.push(format!(
                    "own surface: the compositor refused the buffer of {refused} cut to {:?}",
                    key.1
                ));
                events.refused.push(*key);
            }
            _ => return,
        }
        params.destroy();
    }

    wayland_client::event_created_child!(Events, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

impl Dispatch<WpPresentationFeedback, ()> for Events {
    fn event(
        events: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented { flags, .. } => {
                events.presented += 1;
                if let WEnum::Value(flags) = flags
                    && flags.contains(Kind::ZeroCopy)
                {
                    events.zero_copy += 1;
                }
            }
            wp_presentation_feedback::Event::Discarded => events.discarded += 1,
            _ => {}
        }
    }
}
