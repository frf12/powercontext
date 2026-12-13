// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Startup sizing for model requests. Response buffers and fallback routes have
//! their own limits and do not participate in Core's input delegation.

use pc_gateway_types::ContextProtectionCapabilities;

const MIB: u64 = 1024 * 1024;

pub(super) fn configured_limit() -> Result<Option<usize>, &'static str> {
    let Some(value) = std::env::var_os("PC_GATEWAY_MAX_BODY_BYTES") else {
        return Ok(None);
    };
    value
        .to_str()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())
        .map(Some)
        .ok_or("PC_GATEWAY_MAX_BODY_BYTES must be a non-negative integer in bytes")
}

/// Returns the per-request limit and the shared budget for large requests.
/// A zero budget leaves legacy deployments on their existing concurrency limits.
pub(super) fn model_limits(
    capabilities: Option<&ContextProtectionCapabilities>,
    configured: Option<usize>,
) -> (usize, usize) {
    let Some(caps) = capabilities else {
        return (0, 0);
    };
    let Some(legacy) = caps.input_payload_limit() else {
        return (0, 0);
    };
    if caps.enforcing || !caps.limits.gateway_managed_input {
        return (configured.map_or(legacy, |limit| limit.min(legacy)), 0);
    }
    let (automatic, budget) = memory_limits(total_memory());
    (configured.unwrap_or(automatic), budget)
}

fn memory_limits(memory: Option<u64>) -> (usize, usize) {
    let bytes = memory.unwrap_or(0);
    let limit = (bytes / 16).clamp(512 * MIB, 2048 * MIB);
    let budget = (bytes / 32).max(64 * MIB);
    (
        limit as usize,
        usize::try_from(budget).unwrap_or(usize::MAX),
    )
}

#[cfg(target_os = "macos")]
fn total_memory() -> Option<u64> {
    let mut bytes = 0_u64;
    let mut size = std::mem::size_of_val(&bytes);
    // SAFETY: hw.memsize returns a uint64_t. Both out pointers are valid for
    // the entire call and the null input pointer requests a read only.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&raw mut bytes).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && size == std::mem::size_of_val(&bytes)).then_some(bytes)
}

#[cfg(target_os = "linux")]
fn total_memory() -> Option<u64> {
    linux_memory(|path| std::fs::read_to_string(path).ok())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn total_memory() -> Option<u64> {
    None
}

#[cfg(any(target_os = "linux", test))]
fn linux_memory(read: impl Fn(&std::path::Path) -> Option<String>) -> Option<u64> {
    use std::path::{Component, Path};

    let mut memory = read(Path::new("/proc/meminfo")).and_then(|text| {
        let total = text
            .lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))?;
        total
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    });
    let memberships = read(Path::new("/proc/self/cgroup")).unwrap_or_default();
    let mounts = read(Path::new("/proc/self/mountinfo")).unwrap_or_default();
    // A container may expose only a subtree of the host hierarchy. Always check
    // the visible mount root and all visible ancestors of this process's group.
    for (unified, filename, default_mount) in [
        (true, "memory.max", "/sys/fs/cgroup"),
        (false, "memory.limit_in_bytes", "/sys/fs/cgroup/memory"),
    ] {
        let membership = memberships.lines().find_map(|line| {
            let mut fields = line.splitn(3, ':');
            let _id = fields.next()?;
            let controllers = fields.next()?;
            let path = fields.next()?;
            let matched = if unified {
                controllers.is_empty()
            } else {
                controllers.split(',').any(|c| c == "memory")
            };
            matched.then_some(Path::new(path))
        });
        let (root, mount) = mounts
            .lines()
            .find_map(|line| {
                let (left, right) = line.split_once(" - ")?;
                let mut fs = right.split_whitespace();
                match (unified, fs.next()?) {
                    (true, "cgroup2") => (),
                    (false, "cgroup") if fs.nth(1)?.split(',').any(|c| c == "memory") => (),
                    _ => return None,
                }
                let mut fields = left.split_whitespace();
                Some((Path::new(fields.nth(3)?), Path::new(fields.next()?)))
            })
            .unwrap_or((Path::new("/"), Path::new(default_mount)));
        let relative = membership
            .and_then(|path| {
                path.strip_prefix(root)
                    .or_else(|_| path.strip_prefix("/"))
                    .ok()
            })
            .filter(|path| path.components().all(|c| matches!(c, Component::Normal(_))))
            .unwrap_or(Path::new(""));
        let leaf = mount.join(relative);
        for directory in leaf.ancestors().take_while(|dir| dir.starts_with(mount)) {
            let Some(text) = read(&directory.join(filename)) else {
                continue;
            };
            // v2 uses "max"; v1 represents an unlimited group by a page-aligned LONG_MAX.
            if let Ok(limit) = text.trim().parse::<u64>() {
                if limit < (1 << 62) {
                    memory = Some(memory.map_or(limit, |host| host.min(limit)));
                }
            }
        }
    }
    memory
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_sizes_have_separate_floors_and_only_the_request_is_capped() {
        let mib = MIB as usize;
        assert_eq!(memory_limits(None), (512 * mib, 64 * mib));
        assert_eq!(memory_limits(Some(1024 * MIB)), (512 * mib, 64 * mib));
        assert_eq!(
            memory_limits(Some(16 * 1024 * MIB)),
            (1024 * mib, 512 * mib)
        );
        assert_eq!(
            memory_limits(Some(96 * 1024 * MIB)),
            (2048 * mib, 3072 * mib)
        );
    }

    #[test]
    fn nested_cgroup_limits_include_the_mount_root_and_parent_groups() {
        for (v1_worker, v2_parent, expected_mib) in [
            ("4294967296", "8589934592", 4096),
            ("9223372036854771712", "8589934592", 8192),
            ("9223372036854771712", "max", 32768),
        ] {
            let memory = linux_memory(|path| {
                let value = match path.to_str()? {
                    "/proc/meminfo" => "MemTotal: 33554432 kB",
                    "/proc/self/cgroup" => "0::/tenant/worker\n2:cpu,memory:/tenant/worker",
                    "/proc/self/mountinfo" => concat!(
                        "1 0 0:1 / /sys/fs/cgroup rw - cgroup2 cgroup rw\n",
                        "2 0 0:2 /tenant /limits rw - cgroup cgroup rw,cpu,memory",
                    ),
                    "/sys/fs/cgroup/tenant/worker/memory.max" => "max",
                    "/sys/fs/cgroup/tenant/memory.max" => v2_parent,
                    "/limits/memory.limit_in_bytes" => "68719476736",
                    "/limits/worker/memory.limit_in_bytes" => v1_worker,
                    _ => return None,
                };
                Some(value.to_owned())
            });
            assert_eq!(memory, Some(expected_mib * MIB));
        }
    }

    #[test]
    fn default_mount_limits_work_without_proc_metadata() {
        assert_eq!(linux_memory(|_| None), None);
        let memory = linux_memory(|path| {
            (path == std::path::Path::new("/sys/fs/cgroup/memory.max"))
                .then(|| "2147483648\n".to_owned())
        });
        assert_eq!(memory, Some(2048 * MIB));
    }
}
