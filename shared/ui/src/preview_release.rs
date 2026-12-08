//! The machines' screen previews the window has drawn, let go of when the host replaces them.
//!
//! GPUI keeps what it decoded for each `Arc<Image>` it draws (in `App`'s asset cache, by the image's
//! id) and its texture in each window's sprite atlas, until the app takes both out. A running
//! machine's preview is a new image every few seconds (the Mac app snaps one every 3 s), so without
//! this every old one stays: about 6 MB each on the Mac, 60 MB a minute.

use crate::model::AppModel;
use gpui::{App, Image, Window};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The previews handed to `img()` and not yet let go of, by image id.
#[derive(Default)]
pub(crate) struct DrawnPreviews {
    drawn: HashMap<u64, Arc<Image>>,
}

impl DrawnPreviews {
    /// Notes `image` as drawn: GPUI has been asked to decode it.
    pub(crate) fn drawn(&mut self, image: &Arc<Image>) {
        self.drawn.entry(image.id()).or_insert_with(|| image.clone());
    }

    /// Takes out the drawn previews no machine in `model` shows any more: replaced, or the machine gone.
    /// Previews never drawn are not here, so letting go of these starts no decode.
    pub(crate) fn take_gone(&mut self, model: &AppModel) -> Vec<Arc<Image>> {
        let live: HashSet<u64> =
            model.machines.iter().filter_map(|m| m.preview_image.as_ref()).map(|image| image.id()).collect();
        let gone: Vec<u64> = self.drawn.keys().filter(|id| !live.contains(id)).copied().collect();
        gone.into_iter().filter_map(|id| self.drawn.remove(&id)).collect()
    }
}

/// Lets go of a drawn preview: its texture in every window's atlas, then GPUI's decoded copy.
pub(crate) fn release(image: Arc<Image>, window: &mut Window, cx: &mut App) {
    // It was drawn, so this reads the decode already asked for and starts none. Still decoding:
    // nothing reached an atlas yet, and taking the asset out drops the decode.
    if let Some(render) = image.clone().get_render_image(window, cx) {
        cx.drop_image(render, Some(window));
    }
    image.remove_asset(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MachineStatus, MachineVm};

    fn model_with(previews: &[(&str, Option<Arc<Image>>)]) -> AppModel {
        AppModel {
            machines: previews
                .iter()
                .map(|(id, preview)| MachineVm {
                    id: (*id).into(),
                    status: MachineStatus::Running,
                    preview_image: preview.clone(),
                    ..MachineVm::default()
                })
                .collect(),
            ..AppModel::default()
        }
    }

    #[test]
    fn each_replaced_preview_is_let_go_of_once_and_the_shown_one_never() {
        let mut drawn = DrawnPreviews::default();
        let mut released = Vec::new();
        let mut shown = crate::png_image(vec![0]);
        drawn.drawn(&shown);
        for n in 1..=50u8 {
            let next = crate::png_image(vec![n]);
            let model = model_with(&[("a", Some(next.clone()))]);
            released.extend(drawn.take_gone(&model).into_iter().map(|image| image.id()));
            assert!(!released.contains(&next.id()));
            drawn.drawn(&next);
            // Drawn again in the next frame: still one entry.
            drawn.drawn(&next);
            assert!(drawn.take_gone(&model).is_empty());
            shown = next;
        }
        let expected: Vec<u64> = (0..50u8).map(|n| crate::png_image(vec![n]).id()).collect();
        assert_eq!(released, expected);
        assert_eq!(drawn.drawn.len(), 1);
        assert!(drawn.drawn.contains_key(&shown.id()));
    }

    #[test]
    fn previews_never_drawn_are_not_let_go_of() {
        let mut drawn = DrawnPreviews::default();
        // Another tab shows: the host replaces the preview, the window draws none of them.
        for n in 0..10u8 {
            let model = model_with(&[("a", Some(crate::png_image(vec![n])))]);
            assert!(drawn.take_gone(&model).is_empty());
        }
        assert!(drawn.drawn.is_empty());
    }

    #[test]
    fn a_machine_gone_or_stopped_lets_its_preview_go() {
        let mut drawn = DrawnPreviews::default();
        let a = crate::png_image(vec![1]);
        let b = crate::png_image(vec![2]);
        drawn.drawn(&a);
        drawn.drawn(&b);
        let gone = drawn.take_gone(&model_with(&[("a", Some(a.clone())), ("b", None)]));
        assert_eq!(gone.iter().map(|image| image.id()).collect::<Vec<_>>(), vec![b.id()]);
        let gone = drawn.take_gone(&model_with(&[]));
        assert_eq!(gone.iter().map(|image| image.id()).collect::<Vec<_>>(), vec![a.id()]);
        assert!(drawn.drawn.is_empty());
    }
}
