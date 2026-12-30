//! The names of the addresses of one capture.

use super::symbols::ModuleMap;
use guesthouse_lens_capture::{FrameName, UNKNOWN_FRAME, is_system_frame};
use std::collections::HashMap;

/// The most addresses whose names are kept at hand. Those of any more are made again each time.
const MAX_KEPT: usize = 65_536;

/// The names the worker found, and where every module was for the addresses it has none for.
#[derive(Debug, Default)]
pub struct Names {
    modules: ModuleMap,
    known: HashMap<u64, String>,
}

impl Names {
    pub fn of(modules: ModuleMap) -> Self {
        Self { modules, known: HashMap::new() }
    }

    pub fn modules(&self) -> &ModuleMap {
        &self.modules
    }

    /// Takes the worker's answer to `addrs`, one name or none for each.
    pub fn add(&mut self, addrs: &[u64], names: Vec<Option<String>>) {
        let named = addrs.iter().zip(names).filter_map(|(&addr, name)| Some((addr, name?)));
        self.known.extend(named);
    }

    /// The name, or else module and offset, or the bare address outside of any module.
    pub fn name_of(&self, addr: u64) -> String {
        self.known.get(&addr).cloned().unwrap_or_else(|| self.modules.format_offset(addr))
    }
}

/// Names whole callstacks, each by the one frame that says most: the first in the command's own code, or else
/// the innermost. A run has hundreds of thousands of them, so nothing more of a stack is kept, and the names
/// are shared.
pub struct StackNames<'a> {
    names: &'a Names,
    /// Each name, and whether it is one of Windows' own code.
    kept: HashMap<u64, (FrameName, bool)>,
}

impl<'a> StackNames<'a> {
    pub fn of(names: &'a Names) -> Self {
        Self { names, kept: HashMap::new() }
    }

    pub fn frame_of(&mut self, addrs: &[u64]) -> FrameName {
        let mut innermost = None;
        for &addr in addrs {
            let (name, is_system) = self.look_up(addr);
            if !is_system {
                return name;
            }
            innermost.get_or_insert(name);
        }
        innermost.unwrap_or_else(|| UNKNOWN_FRAME.into())
    }

    fn look_up(&mut self, addr: u64) -> (FrameName, bool) {
        if let Some(kept) = self.kept.get(&addr) {
            return kept.clone();
        }
        let name = self.names.name_of(addr);
        let found = (FrameName::from(name.as_str()), is_system_frame(&name));
        if self.kept.len() < MAX_KEPT {
            self.kept.insert(addr, found.clone());
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_without_a_name_is_said_as_module_and_offset() {
        let mut modules = ModuleMap::default();
        modules.insert(0x1000, 0x100, r"C:\game\game.exe");
        let mut names = Names::of(modules);
        names.add(&[0x1010, 0x1020], vec![Some("game.exe!Tick".to_owned()), None]);
        assert_eq!(names.name_of(0x1010), "game.exe!Tick");
        assert_eq!(names.name_of(0x1020), "game.exe+0x20");
        assert_eq!(names.name_of(0x9000), "0x9000");
    }

    #[test]
    fn a_stack_goes_by_its_first_own_frame_and_equal_ones_share_it() {
        let mut modules = ModuleMap::default();
        modules.insert(0x1000, 0x100, r"C:\game\game.exe");
        modules.insert(0x5000, 0x100, r"C:\Windows\System32\ntdll.dll");
        let names = Names::of(modules);
        let mut stacks = StackNames::of(&names);
        let one = stacks.frame_of(&[0x5001, 0x1001, 0x1002]);
        let other = stacks.frame_of(&[0x5002, 0x1001]);
        assert_eq!(&*one, "game.exe+0x1");
        assert!(FrameName::ptr_eq(&one, &other));
        assert_eq!(&*stacks.frame_of(&[0x5001, 0x5002]), "ntdll.dll+0x1");
        assert_eq!(&*stacks.frame_of(&[]), UNKNOWN_FRAME);
    }
}
