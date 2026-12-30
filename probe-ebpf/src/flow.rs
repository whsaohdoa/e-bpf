use core::ptr::addr_of_mut;

use aya_ebpf::{
    Global,
    bindings::bpf_spin_lock,
    btf_maps::Array,
    helpers::{bpf_spin_lock, bpf_spin_unlock},
    macros::btf_map,
};
use probe_common::{
    MatchFields, STATS_FLOW_EXPIRED, STATS_FLOW_FIRST, STATS_FLOW_REPEAT, STATS_FLOW_REPLACED,
    STATS_FLOW_UNKNOWN, STATS_FLOW_UPDATE_FAILED,
    flow::{FLOW_BUCKETS, FLOW_WAYS, FlowKey, FlowSlot, Observation, record},
};

use crate::stat_inc;

#[unsafe(no_mangle)]
pub(crate) static FLOW_ENABLED: Global<u8> = Global::new(0);

#[repr(C)]
struct FlowBucket {
    lock: bpf_spin_lock,
    reserved: u32,
    slots: [FlowSlot; FLOW_WAYS],
}

#[btf_map]
static FLOWS: Array<FlowBucket, FLOW_BUCKETS> = Array::new();

#[inline(never)]
pub(crate) fn track(fields: &MatchFields, src_port: u16, now_ns: u64, reliable_tuple: bool) {
    if !reliable_tuple {
        stat_inc(STATS_FLOW_UNKNOWN);
        return;
    }
    let key = FlowKey::from_fields(fields, src_port);
    let Some(bucket) = FLOWS.get_ptr_mut(key.bucket()) else {
        stat_inc(STATS_FLOW_UPDATE_FAILED);
        return;
    };
    // SAFETY: the BTF array supplies a stable, aligned bucket. The exclusive
    // slot reference is created and used under this bucket's lock only.
    let (observation, replaced) = unsafe {
        let lock = addr_of_mut!((*bucket).lock);
        bpf_spin_lock(lock);
        let result = record(&mut *addr_of_mut!((*bucket).slots), &key, now_ns);
        bpf_spin_unlock(lock);
        result
    };

    stat_inc(match observation {
        Observation::First => STATS_FLOW_FIRST,
        Observation::Repeat => STATS_FLOW_REPEAT,
        Observation::Expired => STATS_FLOW_EXPIRED,
        Observation::Unknown => STATS_FLOW_UNKNOWN,
    });
    if replaced {
        stat_inc(STATS_FLOW_REPLACED);
    }
}
