#!/usr/bin/env python3
"""Check the real clip ABI, VM boundary, and sink together on the host."""
from pathlib import Path
import subprocess
import tempfile
from source_contract import toolchain

ROOT = Path(__file__).resolve().parents[2]


def main():
    harness = r'''
#![allow(dead_code)]
extern crate alloc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
struct Mutex<T>(std::sync::Mutex<T>);
impl<T> Mutex<T> {
    const fn new(t:T)->Self { Self(std::sync::Mutex::new(t)) }
    fn lock(&self)->std::sync::MutexGuard<'_,T> { self.0.lock().unwrap() }
}
#[path="@SINK@"] mod sink;
pub(crate) static SINK:Mutex<sink::Sink>=Mutex::new(sink::Sink::new());
#[path="@HANDOFF@"] mod handoff;
mod audio_playback {
    pub(crate) use crate::sink::{MAX_SPEECH_TEXT_BYTES, ProducerOwner, SPEECH_STATE_HEADER_BYTES, validate_append_size, validate_size};
    pub(crate) use crate::{SINK, monotonic_millis};
}
static MODE:AtomicU8=AtomicU8::new(0);
static START:AtomicUsize=AtomicUsize::new(0);
static END:AtomicUsize=AtomicUsize::new(0);
static GENERATION:AtomicUsize=AtomicUsize::new(1);
static PTTS:AtomicU8=AtomicU8::new(0);
pub(crate) fn monotonic_millis()->u64 { 0 }
mod hv {
    pub const TRUEOS_VM_ID_LIMIT: usize = 64;
    pub fn current_hull_guest_context_vm_id()->Option<u8> {
        (super::MODE.load(super::Ordering::SeqCst)==1).then_some(7)
    }
    pub fn current_guest_execution_context_vm_id()->Option<u8> {
        (super::MODE.load(super::Ordering::SeqCst)==2).then_some(7)
    }
    pub fn vm_run_generation(vm:u8)->Option<u64> {
        (vm==7).then(|| super::GENERATION.load(super::Ordering::SeqCst) as u64)
    }
    pub fn with_blueprint_network_identity<T>(vm:u8,generation:u64,f:impl FnOnce(&str,bool)->T)->Option<T> {
        (vm_run_generation(vm)==Some(generation)).then(|| {
            let archive=match super::PTTS.load(super::Ordering::SeqCst) {
                1 => "/blobs/ptts.bp",
                2 => "/blobs/emomodel.bp",
                3 | 4 => "codex.bp",
                _ => "other.bp",
            };
            f(archive, false)
        })
    }
}
mod access_key_db {
    pub fn principal_for_vm(vm: u8) -> Option<u8> {
        (vm == 7 && super::PTTS.load(super::Ordering::SeqCst) == 3).then_some(vm)
    }
}
mod spirit { pub mod lilly_protocol {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SpeechCue { Continue, Thought, Answer, Done, End, Abort }
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SpeechTurn { pub vm_id:u8, pub generation:u64, pub turn:u64 }
    pub static EVENTS:super::super::Mutex<Vec<(SpeechTurn,u64,SpeechCue)>>=super::super::Mutex::new(Vec::new());
    pub fn speech_event(turn:SpeechTurn,stream:u64,cue:SpeechCue) {
        EVENTS.lock().push((turn,stream,cue));
    }
} }
mod allocators {
    pub fn with_host_alloc_domain_strong<T>(f:impl FnOnce()->T)->T { f() }
    pub fn hv_guest_heap_bounds(vm:u8)->Option<(usize,usize)> {
        (vm==7).then(|| (super::START.load(super::Ordering::SeqCst),super::END.load(super::Ordering::SeqCst)))
    }
}
mod native_abi {
    pub fn abi_read_bytes<'a>(p:*const u8,n:usize)->Option<&'a[u8]> {
        if n==0 {Some(&[])} else if p.is_null() {None} else {Some(unsafe {std::slice::from_raw_parts(p,n)})}
    }
}
mod trueos_vm { pub mod vmcall {
    pub const OP_BP_HTTP_AUDIO_CLIP_SUBMIT_V1:u32=0x259;
    pub const OP_BP_HTTP_AUDIO_STREAM_V1:u32=0x25b;
    pub const STATUS_OK:u32=0;
    pub fn call(op:u32,address:u64,bytes:u64)->(u32,u64) {
        assert_eq!(op,OP_BP_HTTP_AUDIO_CLIP_SUBMIT_V1);
        (STATUS_OK,crate::handoff::submit_guest(7,address,bytes) as i64 as u64)
    }
    pub fn call_with_payload(op:u32,action:u64,token:u64,bytes:&[u8],out:&mut [u8])->(u32,u64) {
        assert_eq!(op,OP_BP_HTTP_AUDIO_STREAM_V1);
        if action==crate::handoff::SPEECH_QUERY {
            assert!(bytes.is_empty());
            assert_eq!(crate::handoff::speech_query_capacity(token),Some(out.len()));
            return (STATUS_OK,crate::handoff::query_speech_guest(7,out) as u64);
        }
        (STATUS_OK,crate::handoff::stream_guest(7,action,token,bytes) as u64)
    }
} }
#[test]
fn codex_voice_output_cannot_be_routed_to_http_or_retained_as_a_clip() {
    use sink::{OutputBucket, ProducerOwner};
    *SINK.lock() = sink::Sink::new();
    PTTS.store(4, Ordering::SeqCst);
    assert_eq!(handoff::stream_guest(7, 10, 0, &[]), -13);
    PTTS.store(3, Ordering::SeqCst);

    let existing_clip = {
        let mut sink = SINK.lock();
        sink.submit(ProducerOwner::Host, &[1, 0, 1, 0]).unwrap();
        sink.render(&mut [0; 4]);
        let existing_clip = sink.snapshot().unwrap().id;
        sink.set_local_playback(true);
        sink.set_http_rendering(true);
        existing_clip
    };
    let token = handoff::stream_guest(7, 10, 0, &[]);
    assert!(token > 0);
    let token = token as u64;
    let pcm = [5, 0, 9, 0].repeat(6_000);
    assert_eq!(handoff::stream_guest(7, 1, token, &pcm), 0);
    assert_eq!(handoff::stream_guest(7, 4, token, &[]), 1);
    {
        let mut sink = SINK.lock();
        assert_eq!(sink.http_active_ids(), [None, None]);
        assert!(!sink.toggle_route(token, OutputBucket::Http, hv::vm_run_generation));
        assert!(!sink.stream_active(ProducerOwner::Host, token));
        let mut public = [1; 8];
        sink.render(&mut public);
        assert_eq!(public, [0; 8]);
        let mut analog = [[0; 2]; 2];
        sink.render_local(&mut analog, 0);
        assert_eq!(analog, [[5, 9]; 2]);
    }
    assert_eq!(handoff::stream_guest(7, 2, token, &[]), 0);
    {
        let mut sink = SINK.lock();
        assert_eq!(sink.snapshot().unwrap().id, existing_clip);
        assert_eq!(sink.http_active_ids(), [None, None]);
        assert!(!sink.toggle_route(token, OutputBucket::Http, hv::vm_run_generation));
    }
    assert_eq!(handoff::stream_guest(7, 3, token, &[]), 0);
    assert_eq!(handoff::stream_guest(7, 4, token, &[]), 0);

    let token = handoff::stream_guest(7, 10, 0, &[]) as u64;
    assert_eq!(handoff::stream_guest(7, 1, token, &pcm), 0);
    assert_eq!(handoff::stream_guest(7, 2, token, &[]), 0);
    handoff::release_vm(7, hv::vm_run_generation(7).unwrap());
    assert!(!SINK.lock().active_ids().contains(&Some(token)));
    *SINK.lock() = sink::Sink::new();
    PTTS.store(0, Ordering::SeqCst);
}

#[test]
fn pointer_boundaries_copy_lifetime_and_native_vm_paths() {
    let bytes=vec![1u8,2,3,4,5,6,7,8];
    let ptr=bytes.as_ptr() as usize;
    START.store(ptr,Ordering::SeqCst); END.store(ptr+bytes.len(),Ordering::SeqCst);
    assert_eq!(handoff::submit_guest(8,ptr as u64,8),-14);
    assert_eq!(handoff::submit_guest(7,0,8),-14);
    assert_eq!(handoff::submit_guest(7,(ptr-1) as u64,8),-14);
    assert_eq!(handoff::submit_guest(7,(ptr+4) as u64,8),-14);
    assert_eq!(handoff::submit_guest(7,(ptr+8) as u64,4),-14);
    assert_eq!(handoff::submit_guest(7,u64::MAX-1,4),-14);
    assert_eq!(handoff::submit_guest(7,ptr as u64,2),-22);
    assert_eq!(handoff::submit_guest(7,ptr as u64,(sink::MAX_CLIP_BYTES+4) as u64),-27);
    for mode in [0,1,2] {
        MODE.store(mode,Ordering::SeqCst);
        assert_eq!(unsafe {handoff::trueos_cabi_http_audio_clip_submit_v1(bytes.as_ptr(),8)},0);
        let expected_owner = if mode == 0 {
            sink::ProducerOwner::Host
        } else {
            sink::ProducerOwner::Vm { id: 7, generation: GENERATION.load(Ordering::SeqCst) as u64 }
        };
        assert_eq!(SINK.lock().route_sources()[0].unwrap().owner, expected_owner);
        let mut out=[0;8]; SINK.lock().render(&mut out); assert_eq!(out,bytes.as_slice());
    }
    MODE.store(0,Ordering::SeqCst);
    // Both submissions outlive their caller and occupy separate playback slots.
    let mut silent=[1;8]; SINK.lock().render(&mut silent); assert_eq!(silent,[0;8]);
    {
        let clip=vec![123u8,0,56,254,21,3,13,252];
        assert_eq!(unsafe {handoff::trueos_cabi_http_audio_clip_submit_v1(clip.as_ptr(),clip.len())},0);
    }
    let competing=[9u8,0,9,0];
    assert_eq!(unsafe {handoff::trueos_cabi_http_audio_clip_submit_v1(competing.as_ptr(),competing.len())},0);
    let mut out=[0;8]; let mut other=[0;8];
    let reports=SINK.lock().render_sources(&mut out,&mut other);
    assert_eq!(out,[123,0,56,254,21,3,13,252]);
    assert_eq!(other,[9,0,9,0,0,0,0,0]);
    assert_eq!((reports[0].bytes,reports[1].bytes),(8,4));
    SINK.lock().render(&mut out); assert_eq!(out,[0;8]);
}
#[test]
fn progressive_handoff_uses_bounded_guest_payload_and_generation() {
    *SINK.lock()=sink::Sink::new();
    let mut pcm=vec![1u8,2,3,4,5,6,7,8];
    let ptr=pcm.as_ptr() as usize;
    START.store(ptr,Ordering::SeqCst); END.store(ptr+pcm.len(),Ordering::SeqCst);
    let stream=handoff::trueos_cabi_http_audio_stream_v1;
    let null=core::ptr::null();
    MODE.store(1,Ordering::SeqCst);
    let id=unsafe { stream(0,0,null,0) };
    assert!(id>0);
    let id=id as u64;
    assert_eq!(unsafe {stream(4,id,null,0)},1);
    assert_eq!(unsafe {stream(4,id,pcm.as_ptr(),4)},-22);
    let other=unsafe {stream(0,0,null,0)};
    assert!(other>0);
    assert_eq!(unsafe {stream(0,0,null,0)},-16);
    assert_eq!(unsafe {stream(3,other as u64,null,0)},0);
    assert_eq!(unsafe {stream(1,id,null,4)},-14);
    assert_eq!(unsafe {stream(1,id,pcm.as_ptr(),2)},-22);
    assert_eq!(unsafe {stream(1,id,pcm.as_ptr(),sink::MAX_APPEND_BYTES+4)},-27);
    assert_eq!(unsafe {stream(1,id,pcm.as_ptr(),12)},-14);
    assert_eq!(unsafe {stream(1,id,pcm.as_ptr(),8)},0);
    pcm.fill(0);
    assert!(SINK.lock().snapshot().is_none());
    GENERATION.store(2,Ordering::SeqCst);
    assert_eq!(unsafe {stream(2,id,null,0)},-13);
    GENERATION.store(1,Ordering::SeqCst);
    assert_eq!(unsafe {stream(2,id,null,0)},0);
    assert_eq!(unsafe {stream(4,id,null,0)},1);
    let mut output=[0;8];
    assert_eq!(SINK.lock().render(&mut output)[0].first,Some((id,0)));
    assert_eq!(output,[1,2,3,4,5,6,7,8]);
    assert_eq!(unsafe {stream(4,id,null,0)},0);
    assert_eq!(unsafe {stream(4,999,null,0)},0);
    assert_eq!(SINK.lock().snapshot().unwrap().id,id);
    let next=unsafe {stream(0,0,null,0)};
    assert!(next>id as i64);
    handoff::release_vm(7,1);
    assert_eq!(unsafe {stream(2,next as u64,null,0)},-2);
    MODE.store(0,Ordering::SeqCst);
}

#[test]
fn analog_monitor_begin_uses_the_same_abi_across_execution_modes() {
    let frame = [5, 0, 9, 0];
    let pcm = frame.repeat(48_000 * 32 / 1000);
    let ptr = pcm.as_ptr() as usize;
    START.store(ptr, Ordering::SeqCst);
    END.store(ptr + pcm.len(), Ordering::SeqCst);
    let stream = handoff::trueos_cabi_http_audio_stream_v1;
    let null = core::ptr::null();
    for mode in [0, 1, 2] {
        let mut sink = SINK.lock();
        *sink = sink::Sink::new();
        sink.set_local_playback(true);
        sink.set_http_rendering(true);
        drop(sink);
        MODE.store(mode, Ordering::SeqCst);

        assert_eq!(unsafe { stream(5, 1, null, 0) }, -22);
        assert_eq!(unsafe { stream(5, 0, pcm.as_ptr(), 4) }, -22);
        let id = unsafe { stream(5, 0, null, 0) };
        assert!(id > 0);
        assert_eq!(unsafe { stream(1, id as u64, pcm.as_ptr(), pcm.len()) }, 0);

        let mut jack = [[0; 2]; 1];
        let mut first = [0; 4];
        let mut second = [0; 4];
        let mut sink = SINK.lock();
        sink.render_local(&mut jack, 0);
        assert_eq!(jack, [[5, 9]]);
        assert_eq!(sink.render_sources(&mut first, &mut second)[0].bytes, 0);
    }
    *SINK.lock() = sink::Sink::new();
    MODE.store(0, Ordering::SeqCst);
}

#[test]
fn ptts_speech_metadata_requires_owned_pcm_and_a_current_ptts_guest() {
    use spirit::lilly_protocol::{EVENTS,SpeechCue,SpeechTurn};
    *SINK.lock()=sink::Sink::new();
    let frame=[1u8,2,3,4];
    let mut event=[0u8;9];
    event[0]=1;
    event[1..].copy_from_slice(&50u64.to_le_bytes());
    let id=handoff::stream_guest(7,0,0,&[]) as u64;
    assert!(id>0);
    PTTS.store(1,Ordering::SeqCst);
    assert_eq!(handoff::stream_guest(7,6,id,&event),-13);
    assert_eq!(handoff::stream_guest(7,1,id,&frame),0);
    PTTS.store(0,Ordering::SeqCst);
    assert_eq!(handoff::stream_guest(7,6,id,&event),-13);
    PTTS.store(1,Ordering::SeqCst);
    GENERATION.store(2,Ordering::SeqCst);
    assert_eq!(handoff::stream_guest(7,6,id,&event),-13);
    GENERATION.store(1,Ordering::SeqCst);
    assert_eq!(handoff::stream_guest(7,6,0,&event),-22);
    assert_eq!(handoff::stream_guest(7,6,id,&event[..8]),-22);

    let ptr=event.as_ptr() as usize;
    START.store(ptr,Ordering::SeqCst);
    END.store(ptr+event.len(),Ordering::SeqCst);
    MODE.store(1,Ordering::SeqCst);
    let stream=handoff::trueos_cabi_http_audio_stream_v1;
    assert_eq!(unsafe { stream(6,id,event.as_ptr(),event.len()) },0);
    event[0]=4;
    assert_eq!(unsafe { stream(6,id,event.as_ptr(),event.len()) },-22);
    assert_eq!(unsafe { stream(6,0,event.as_ptr(),event.len()) },0);
    event[0]=5;
    assert_eq!(unsafe { stream(6,id,event.as_ptr(),event.len()) },-22);
    assert_eq!(unsafe { stream(6,0,event.as_ptr(),event.len()) },0);
    let turn=SpeechTurn { vm_id:7,generation:1,turn:50 };
    assert_eq!(*EVENTS.lock(),[(turn,id,SpeechCue::Thought),(turn,0,SpeechCue::End),(turn,0,SpeechCue::Abort)]);
    MODE.store(0,Ordering::SeqCst);
    PTTS.store(0,Ordering::SeqCst);
    *SINK.lock()=sink::Sink::new();
}

#[test]
fn speech_chunks_follow_native_playback_across_intro_boundaries_and_stalls() {
    *SINK.lock()=sink::Sink::new();
    let id=handoff::stream_guest(7,0,0,&[]) as u64;
    let announce=|start: u64, text: &[u8]| {
        let payload=[start.to_le_bytes().as_slice(),text].concat();
        handoff::stream_guest(7,7,id,&payload)
    };
    let seal=|start: u64, duration: u64| {
        let payload=[start.to_le_bytes(),duration.to_le_bytes()].concat();
        handoff::stream_guest(7,8,id,&payload)
    };
    let query=|out: &mut [u8]| {
        let ptr=out.as_mut_ptr() as usize;
        START.store(ptr,Ordering::SeqCst);
        END.store(ptr+out.len(),Ordering::SeqCst);
        unsafe { handoff::trueos_cabi_http_audio_stream_v1(9,0,out.as_mut_ptr(),out.len()) }
    };
    let check=|out: &[u8], [start,played,duration]: [u64;3], text: &[u8]| {
        let fields: Vec<_>=out[..32].chunks_exact(8)
            .map(|field| u64::from_le_bytes(field.try_into().unwrap())).collect();
        assert_eq!(fields,[id,start,played,duration]);
        assert_eq!(&out[32..32+text.len()],text);
    };
    MODE.store(1,Ordering::SeqCst);
    assert_eq!(announce(10,b"A"),-13);
    PTTS.store(1,Ordering::SeqCst);
    assert_eq!(announce(10,&[0xff]),-22);
    assert_eq!(announce(10,b"A"),0);
    assert_eq!(announce(30,b"early"),-22);
    assert_eq!(query(&mut [0;64]),-13);
    assert_eq!(seal(10,20),0);
    assert_eq!(announce(29,b"overlap"),-22);
    assert_eq!(announce(30,b"Ego"),0);
    assert_eq!(handoff::stream_guest(7,1,id,&[1,2,3,4].repeat(5_760)),0);

    PTTS.store(2,Ordering::SeqCst);
    let mut out=[0;64];
    assert_eq!(query(&mut out),0);
    SINK.lock().render(&mut [0;10*4]);
    assert_eq!(query(&mut out),0);
    SINK.lock().render(&mut [0;4]);
    assert_eq!(query(&mut out),33);
    check(&out,[10,11,20],b"A");
    SINK.lock().render(&mut [0;21*4]);
    assert_eq!(query(&mut [0;32]),-28);
    for mode in [1,2] {
        MODE.store(mode,Ordering::SeqCst);
        assert_eq!(query(&mut out),35);
        check(&out,[30,32,0],b"Ego");
    }
    SINK.lock().render(&mut [0;5_760*4]);
    assert_eq!(query(&mut out),0);

    PTTS.store(1,Ordering::SeqCst);
    assert_eq!(seal(30,6_000),0);
    assert_eq!(handoff::stream_guest(7,1,id,&[1,2,3,4].repeat(5_760)),0);
    assert_eq!(handoff::stream_guest(7,2,id,&[]),0);
    PTTS.store(2,Ordering::SeqCst);
    SINK.lock().render(&mut [0;4]);
    assert_eq!(query(&mut out),35);
    check(&out,[30,5_761,6_000],b"Ego");
    SINK.lock().render(&mut [0;2_000]);
    assert_eq!(query(&mut out),0);
    SINK.lock().render(&mut [0;5_760*4]);
    assert_eq!(query(&mut out),0);

    PTTS.store(0,Ordering::SeqCst);
    MODE.store(0,Ordering::SeqCst);
    *SINK.lock()=sink::Sink::new();
}

#[test]
fn speech_handles_expanded_text_and_advances_on_the_headless_clock() {
    let mut sink=sink::Sink::new();
    let owner=sink::ProducerOwner::Vm { id:7,generation:1 };
    let id=sink.begin(owner,0).unwrap();
    let chunk=vec![b'a';16*1024];
    for start in [2,12,22,32] {
        assert_eq!(sink.announce_speech(owner,id,start,&chunk),Ok(()));
        assert_eq!(sink.seal_speech(owner,id,start,10),Ok(()));
    }
    assert_eq!(sink.announce_speech(owner,id,42,b"more"),Err(-27));
    sink.append(owner,id,&[1,2,3,4].repeat(5_760),0).unwrap();
    let mut out=vec![0;32+chunk.len()];
    assert_eq!(sink.speech_state(&mut out),Ok(0));
    sink.advance_headless(3*4,0);
    assert_eq!(sink.speech_state(&mut out),Ok(32+chunk.len()));
    assert_eq!(u64::from_le_bytes(out[16..24].try_into().unwrap()),3);
    assert_eq!(&out[32..],&chunk);
}
'''.replace('@SINK@', str(ROOT / 'src/r/services/audio_playback/sink.rs')).replace('@HANDOFF@',str(ROOT / 'src/r/services/audio_http/handoff.rs'))
    # Refer to the local VM stub from the otherwise unmodified production module.
    handoff = (ROOT / 'src/r/services/audio_http/handoff.rs').read_text()
    with tempfile.TemporaryDirectory(prefix='trueos-clip-handoff-') as work:
        directory=Path(work)
        fixture=directory/'handoff.rs'
        fixture.write_text(handoff.replace('use crate::r::services::audio_playback::{',
                                           'use crate::trueos_vm;\nuse crate::audio_playback::{'))
        harness=harness.replace(str(ROOT / 'src/r/services/audio_http/handoff.rs'),str(fixture))
        source=directory/'tests.rs'; source.write_text(harness)
        binary=directory/'tests'
        subprocess.run(['rustup','run',toolchain(),'rustc','--edition=2024','--test',str(source),
                        '--cfg','target_os="trueos"','-Aexplicit_builtin_cfgs_in_flags','-o',str(binary)],check=True)
        subprocess.run([str(binary),'--test-threads=1'],check=True)


if __name__ == '__main__':
    main()
