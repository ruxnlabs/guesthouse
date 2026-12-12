//! The cores a machine is pinned to, on whichever CPU this PC has. A guest does best on cores that
//! are alike and share a cache, and three kinds of CPU have a set that is better than the rest:
//!
//! - an AMD part with 3D V-Cache on one of its dies: the cores with the larger L3;
//! - an Intel part with performance and efficiency cores: the performance cores, as the kernel
//!   lists them for its two core kinds (`/sys/devices/cpu_core/cpus` and `cpu_atom/cpus`);
//! - a part whose cores are in several groups with an L3 each, all the same size, as a Ryzen of
//!   two dies without V-Cache: the cores of one group, the one AMD's driver ranks highest where
//!   it ranks them (`cpufreq/amd_pstate_prefcore_ranking`), and the first otherwise.
//!
//! A CPU of one kind of core under one L3 has no set better than the rest. There a machine is pinned
//! to all its cores but the first two, which this PC keeps for itself and for QEMU's own threads, so
//! what the PC does and what the guest does are not on the same cores. A CPU with fewer than six
//! cores has too few to split and nothing to pin to.
//!
//! Which CPU of the set each vCPU gets, and where QEMU's own threads go, is [`crate::pin_layout`]'s
//! to say.

use crate::host::{cpu_list, cpu_numbers, vcache_cpus};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Why a set of cores is the one to pin to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    /// The cores beside the 3D V-Cache.
    VCache,
    /// The performance cores of a CPU that also has efficiency cores.
    Performance,
    /// The cores under one of several L3 caches of the same size.
    OneCache,
    /// Every core but the ones this PC keeps, on a CPU whose cores are all alike.
    AllButKept,
}

/// The cores this PC keeps on a CPU whose cores are all alike, and the fewest such a CPU has to have
/// for a machine to be pinned to the rest.
pub const KEPT_CORES: usize = 2;
const FEWEST_CORES_TO_SPLIT: usize = 6;

impl Group {
    /// What the cores are, to follow "On" or "The".
    pub fn name(self) -> &'static str {
        match self {
            Group::VCache => "V-Cache cores",
            Group::Performance => "performance cores",
            Group::OneCache => "cores that share one cache",
            Group::AllButKept => "cores this PC doesn't keep for itself",
        }
    }
}

/// The cores to pin to, and why those.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preferred {
    pub group: Group,
    /// The CPUs as the kernel numbers them, both threads of a core, in order.
    pub cpus: Vec<u32>,
}

impl Preferred {
    /// "On the performance cores, CPUs 0-15".
    pub fn said(&self) -> String {
        format!("On the {}, CPUs {}", self.group.name(), cpu_list(&self.cpus))
    }
}

/// The cores a pinned machine runs on, with `root` the kernel's folder of CPUs; `None` on a CPU
/// with no set better than the rest.
pub fn preferred(root: &Path) -> Option<Preferred> {
    let found = |group, cpus: Vec<u32>| (!cpus.is_empty()).then_some(Preferred { group, cpus });
    found(Group::VCache, vcache_cpus(root))
        .or_else(|| found(Group::Performance, performance_cpus(root)))
        .or_else(|| found(Group::OneCache, one_cache_cpus(root)))
        .or_else(|| found(Group::AllButKept, all_but_kept_cpus(root)))
}

/// The CPUs to pin to, or none.
pub fn preferred_cpus(root: &Path) -> Vec<u32> {
    preferred(root).map(|found| found.cpus).unwrap_or_default()
}

/// Reads CPUs as the kernel lists them: `0-7,16-23`. A word that isn't a number or a range is
/// left out.
pub(crate) fn parse_list(text: &str) -> Vec<u32> {
    let mut cpus = Vec::new();
    for part in text.trim().split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(first), Ok(last)) = (first.trim().parse::<u32>(), last.trim().parse::<u32>()) {
            cpus.extend(first..=last);
        }
    }
    cpus
}

/// The performance cores of a CPU with two kinds of core, or nothing on any other. The kernel
/// lists each kind beside the folder of CPUs' own parent, and only such a CPU has both lists.
fn performance_cpus(root: &Path) -> Vec<u32> {
    let kind = |name: &str| {
        let file = root.join("../..").join(name).join("cpus");
        parse_list(&fs::read_to_string(file).unwrap_or_default())
    };
    let (performance, efficiency) = (kind("cpu_core"), kind("cpu_atom"));
    if efficiency.is_empty() {
        return Vec::new();
    }
    let there = cpu_numbers(root);
    performance.into_iter().filter(|cpu| there.contains(cpu)).collect()
}

/// The cores under one L3, on a CPU with several: the group AMD's driver ranks highest, or the
/// first where it doesn't say. Nothing on a CPU with one L3, or with none the kernel tells of.
fn one_cache_cpus(root: &Path) -> Vec<u32> {
    // Each group by the list of CPUs that share its L3, which is the same text for all of them.
    let mut groups: BTreeMap<Vec<u32>, u64> = BTreeMap::new();
    for cpu in cpu_numbers(root) {
        let folder = root.join(format!("cpu{cpu}"));
        let shared = fs::read_to_string(folder.join("cache/index3/shared_cpu_list")).unwrap_or_default();
        let group = parse_list(&shared);
        if group.is_empty() {
            return Vec::new();
        }
        let rank = fs::read_to_string(folder.join("cpufreq/amd_pstate_prefcore_ranking"))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .unwrap_or(0);
        *groups.entry(group).or_default() += rank;
    }
    if groups.len() < 2 {
        return Vec::new();
    }
    // The highest rank, and of equals the one with the lowest CPUs, which the map has first.
    let best = groups.values().copied().max().unwrap_or(0);
    groups.into_iter().find(|(_, rank)| *rank == best).map(|(cpus, _)| cpus).unwrap_or_default()
}

/// Every core but the first [`KEPT_CORES`], both threads of each, on a CPU with cores enough. The
/// first are the ones kept: the kernel's own work leans on CPU 0.
fn all_but_kept_cpus(root: &Path) -> Vec<u32> {
    let mut there = cpu_numbers(root);
    there.sort_unstable();
    let cores = crate::pin_layout::cores_of(root, &there);
    if cores.len() < FEWEST_CORES_TO_SPLIT {
        return Vec::new();
    }
    let mut cpus: Vec<u32> = cores.into_iter().skip(KEPT_CORES).flatten().collect();
    cpus.sort_unstable();
    cpus
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;
    use std::path::PathBuf;

    /// A made-up `/sys/devices`, with each CPU's L3 size in KiB, the CPUs it shares it with, and
    /// its rank if it has one.
    fn cpus(scratch: &Scratch, name: &str, each: &[(u32, &str, Option<u32>)]) -> PathBuf {
        for (cpu, (size, shared, rank)) in each.iter().enumerate() {
            let folder = format!("{name}/system/cpu/cpu{cpu}");
            scratch.write(&format!("{folder}/cache/index3/size"), format!("{size}K\n"));
            scratch.write(&format!("{folder}/cache/index3/shared_cpu_list"), format!("{shared}\n"));
            if let Some(rank) = rank {
                scratch.write(&format!("{folder}/cpufreq/amd_pstate_prefcore_ranking"), format!("{rank}\n"));
            }
        }
        scratch.path(name).join("system/cpu")
    }

    #[test]
    fn a_list_of_cpus_reads_as_the_kernel_writes_it() {
        assert_eq!(parse_list("0-3,8,10-11\n"), [0, 1, 2, 3, 8, 10, 11]);
        assert_eq!(parse_list(""), [] as [u32; 0]);
        assert_eq!(parse_list("x,2"), [2]);
    }

    #[test]
    fn the_v_cache_cores_come_first_where_there_are_some() {
        let scratch = Scratch::new();
        let each: Vec<_> = (0..8)
            .map(|cpu| if cpu % 4 < 2 { (98304, "0-1,4-5", None) } else { (32768, "2-3,6-7", None) })
            .collect();
        let found = preferred(&cpus(&scratch, "x3d", &each)).unwrap();
        assert_eq!((found.group, found.cpus.as_slice()), (Group::VCache, [0, 1, 4, 5].as_slice()));
        assert_eq!(found.said(), "On the V-Cache cores, CPUs 0-1,4-5");
    }

    #[test]
    fn a_cpu_of_two_kinds_of_core_pins_to_its_performance_cores() {
        let scratch = Scratch::new();
        let root = cpus(&scratch, "hybrid", &[(30720, "0-7", None); 8]);
        let group = |root: &Path| preferred(root).map(|found| found.group);
        assert_eq!(group(&root), Some(Group::AllButKept), "one L3 and no word of two kinds");
        scratch.write("hybrid/cpu_core/cpus", "0-3\n");
        assert_eq!(group(&root), Some(Group::AllButKept), "performance cores alone are all alike");
        scratch.write("hybrid/cpu_atom/cpus", "4-7\n");
        let found = preferred(&root).unwrap();
        assert_eq!((found.group, found.cpus.as_slice()), (Group::Performance, [0, 1, 2, 3].as_slice()));
    }

    #[test]
    fn two_caches_of_one_size_pin_to_the_higher_ranked_and_to_the_first_unranked() {
        let scratch = Scratch::new();
        let unranked: Vec<_> = (0..8)
            .map(|cpu| if cpu % 4 < 2 { (32768, "0-1,4-5", None) } else { (32768, "2-3,6-7", None) })
            .collect();
        let found = preferred(&cpus(&scratch, "plain", &unranked)).unwrap();
        assert_eq!((found.group, found.cpus.as_slice()), (Group::OneCache, [0, 1, 4, 5].as_slice()));

        let ranked: Vec<_> = (0..8)
            .map(
                |cpu| if cpu % 4 < 2 { (32768, "0-1,4-5", Some(200)) } else { (32768, "2-3,6-7", Some(230)) },
            )
            .collect();
        assert_eq!(preferred_cpus(&cpus(&scratch, "ranked", &ranked)), [2, 3, 6, 7]);
    }

    #[test]
    fn one_cache_for_every_core_pins_to_all_but_the_two_this_pc_keeps() {
        let scratch = Scratch::new();
        // Eight cores of two threads each, numbered as AMD and Intel do: 0-7 and their second threads.
        let root = cpus(&scratch, "one", &[(32768, "0-15", None); 16]);
        for cpu in 0..16 {
            let threads = format!("{},{}\n", cpu % 8, cpu % 8 + 8);
            scratch.write(&format!("one/system/cpu/cpu{cpu}/topology/core_cpus_list"), threads);
        }
        let found = preferred(&root).unwrap();
        assert_eq!(found.group, Group::AllButKept);
        assert_eq!(found.cpus, [2, 3, 4, 5, 6, 7, 10, 11, 12, 13, 14, 15]);
        assert_eq!(found.said(), "On the cores this PC doesn't keep for itself, CPUs 2-7,10-15");
    }

    #[test]
    fn a_cpu_of_few_cores_has_nothing_to_pin_to() {
        let scratch = Scratch::new();
        // A kernel that says nothing of threads has each CPU as a core: five are too few to split.
        assert_eq!(preferred(&cpus(&scratch, "five", &[(16384, "0-4", None); 5])), None);
        assert_eq!(preferred_cpus(&cpus(&scratch, "six", &[(16384, "0-5", None); 6])), [2, 3, 4, 5]);
        // A PC whose kernel says nothing of its CPUs.
        assert_eq!(preferred(&scratch.path("nothing/system/cpu")), None);
    }
}
