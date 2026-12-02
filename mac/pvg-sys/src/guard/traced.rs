// SPDX-License-Identifier: GPL-2.0-or-later
//! What a host trace keeps of a command the guard has passed.

use super::Guard;
use super::ring::{STAMP, Words};
use crate::trace;

impl Guard {
    /// The command at `words`' position, as a trace line will name it.
    pub(super) fn trace_command(&self, words: &Words<'_>, number: u32, length: u32) -> trace::Command {
        let commands = &self.profile.commands;
        let (kind, resources, buffers) = if [commands.run_buffers, commands.run_buffers_2]
            .iter()
            .any(|command| command.number == number)
        {
            ("exec", words.payload(1).unwrap_or(0), words.payload(2).unwrap_or(0))
        } else {
            let kind = [
                (commands.delete_resource.number, "delete_resource"),
                (commands.delete_object.number, "delete_object"),
                (commands.synchronize.number, "synchronize"),
                (commands.unmap_memory.number, "unmap"),
            ]
            .into_iter()
            .find_map(|(command, kind)| (command == number).then_some(kind))
            .unwrap_or("other");
            (kind, 0, 0)
        };
        trace::Command {
            stamp: words.word(STAMP).unwrap_or(0),
            end: words.position.wrapping_add(length),
            kind,
            length,
            resources,
            buffers,
        }
    }
}
