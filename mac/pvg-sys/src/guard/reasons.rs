// SPDX-License-Identifier: GPL-2.0-or-later
//! A short name for each reason, for counting refusals by it.

use super::Why;

impl Why {
    /// One word of lowercase letters and underscores, the same for a reason always: for a count in
    /// the graphics process's `status` line, where a word followed by a number is a count.
    pub fn key(self) -> &'static str {
        match self {
            Self::UnknownRegister => "unknown_register",
            Self::RingIsOn => "ring_is_on",
            Self::RingIsOff => "ring_is_off",
            Self::OtherVersion => "other_version",
            Self::RingLayout => "ring_layout",
            Self::PositionWentBack => "position_went_back",
            Self::PositionTooFar => "position_too_far",
            Self::UnevenWrap => "uneven_wrap",
            Self::BrokenCommand => "broken_command",
            Self::UnknownCommand => "unknown_command",
            Self::ShortCommand => "short_command",
            Self::NoSuchDisplay => "no_such_display",
            Self::DisplayInUse => "display_in_use",
            Self::DisplayNotInUse => "display_not_in_use",
            Self::NotGuestMemory => "not_guest_memory",
            Self::StatePageNotEmpty => "state_page_not_empty",
            Self::TooManyModes => "too_many_modes",
            Self::BehindARefusedCommand => "behind_a_refused_command",
            Self::NotTheKernelTask => "not_the_kernel_task",
            Self::TaskExists => "task_exists",
            Self::NoTask => "no_task",
            Self::TaskLayout => "task_layout",
            Self::PictureNotMapped => "picture_not_mapped",
            Self::ColourTable => "colour_table",
            Self::Spoiled => "spoiled",
            Self::MapperRingLength => "mapper_ring_length",
            Self::MapperLayout => "mapper_layout",
            Self::SurfaceDescription => "surface_description",
            Self::EarlyIsOff => "early_is_off",
            Self::EarlyBlock => "early_block",
            Self::EarlyBlockShorterThanPicture => "early_block_shorter_than_picture",
            Self::EarlyMode => "early_mode",
            Self::TaskId => "task_id",
            Self::NoSuchTask => "no_such_task",
            Self::CommandLayout => "command_layout",
            Self::OutsideTheTask => "outside_the_task",
            Self::ResourceFlags => "resource_flags",
            Self::RingId => "ring_id",
            Self::RingExists => "ring_exists",
            Self::NoSuchRing => "no_such_ring",
            Self::ChildRingLayout => "child_ring_layout",
            Self::NotInAChildRing => "not_in_a_child_ring",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_one_word_that_a_status_line_can_carry() {
        for why in [Why::UnknownRegister, Why::EarlyBlock, Why::BehindARefusedCommand, Why::NotInAChildRing] {
            let key = why.key();
            assert!(key.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'), "{key}");
        }
        assert_eq!(Why::EarlyBlock.key(), "early_block");
    }
}
