#![allow(dead_code, unused_imports)]
extern crate alloc;
#[macro_export]macro_rules! log{($($args:tt)*)=>{()}}
#[macro_export]macro_rules! log_warn{($($args:tt)*)=>{()}}
use std::future::Future;
use std::task::{Context,Poll,Waker};
use std::sync::atomic::{AtomicBool,Ordering};
fn run<T>(future:impl Future<Output=T>)->T{let mut future=std::pin::pin!(future);let mut cx=Context::from_waker(Waker::noop());loop{match future.as_mut().poll(&mut cx){Poll::Ready(value)=>return value,Poll::Pending=>std::thread::yield_now()}}}
mod disc {
 pub mod block {
  #[derive(Clone,Copy,Debug,Eq,PartialEq)]pub enum Error{NotSupported,PermissionDenied,NotReady,InvalidParam,OutOfBounds,Io,Corrupted}
  #[derive(Clone,Copy,Debug,Eq,PartialEq)]pub struct DiscId(u32);impl DiscId{pub const fn raw(self)->u32{self.0}}
  #[derive(Clone,Copy,Debug)]pub struct DeviceHandle(pub u32);impl DeviceHandle{pub fn id(self)->DiscId{DiscId(self.0)}pub fn parent(self)->Option<Self>{None}}
 }
 pub mod access {pub struct Activity;impl Activity{pub fn begin(_:super::block::DeviceHandle)->Result<Self,super::block::Error>{Ok(Self)}}}
}
mod access_key_db{
 static EPOCH:core::sync::atomic::AtomicU64=core::sync::atomic::AtomicU64::new(1);
 pub fn principal_epoch(_:u8)->Option<u64>{Some(EPOCH.load(core::sync::atomic::Ordering::SeqCst))}
 pub fn authorize_record_at(vm:u8,epoch:u64,key:trueos_fs::RecordKey)->Result<(),()>{if Some(epoch)!=principal_epoch(vm){Err(())}else{authorize_record(vm,key)}}
 pub fn workspace_for_vm_at(vm:u8,epoch:u64)->Option<String>{if Some(epoch)==principal_epoch(vm){workspace_for_vm(vm)}else{None}}
 pub fn authorize_protected_workspace_at(vm:u8,epoch:u64,key:trueos_fs::RecordKey)->Result<(),()>{if Some(epoch)!=principal_epoch(vm){Err(())}else{authorize_protected_workspace(vm,key)}}
 pub fn reset_epoch(){EPOCH.store(1,core::sync::atomic::Ordering::SeqCst);}
 pub fn reuse_slot(){EPOCH.fetch_add(1,core::sync::atomic::Ordering::SeqCst);}
 static GRANTS:spin::Mutex<std::collections::BTreeMap<u8,Vec<trueos_fs::RecordKey>>>=spin::Mutex::new(std::collections::BTreeMap::new());
 pub fn authorize_record(vm:u8,key:trueos_fs::RecordKey)->Result<(),()>{if key==trueos_fs::RecordKey::Ffa||GRANTS.lock().get(&vm).is_some_and(|keys|keys.contains(&key)){Ok(())}else{Err(())}}
 pub fn grant(vm:u8,key:trueos_fs::RecordKey){GRANTS.lock().entry(vm).or_default().push(key);}
 pub fn workspace_for_vm(vm:u8)->Option<String>{(vm==1).then(||"apps/demo".into())}
 pub fn authorize_protected_workspace(vm:u8,key:trueos_fs::RecordKey)->Result<(),()>{if vm==1{authorize_record(vm,key)}else{Err(())}}
 pub fn clear(){GRANTS.lock().clear();}
}
mod r{
 pub mod cabi_codes{include!("@CABI_CODES_SOURCE@");}
 pub mod fs{
  pub mod file_watch{pub fn changed(_:crate::disc::block::DiscId,_:&str){}}
  #[path="@CONTENT_TYPE_SOURCE@"]pub mod content_type_boundary;
  #[path="@FS_HTML_SOURCE@"]pub mod fs_html;
  pub mod trueosfs{
   use alloc::{collections::BTreeMap,string::String,vec::Vec};use crate::disc::block;use spin::Mutex;use core::sync::atomic::{AtomicU32,AtomicU64,Ordering};
   const NODE_RECORD_CACHE_CAP:usize=128;
   static NODE_RECORD_CACHE_SEQ:AtomicU64=AtomicU64::new(1);
   static NODE_RECORD_CACHE:Mutex<Vec<NodeRecordCacheEntry>>=Mutex::new(Vec::new());
   pub const TRUEOSFS_LIST_SOFT_CAP:usize=1024;
   static FILE_WRITE_STREAM_SEQ:AtomicU32=AtomicU32::new(1);
   static FILE_WRITE_STREAMS:Mutex<BTreeMap<u32,FileWriteStream>>=Mutex::new(BTreeMap::new());
   pub use trueos_fs::{ContentTypeId,RecordKey,NodeKind,NodeInfo,DirEntry};
   #[derive(Debug)]struct DirListing{entries:Vec<DirEntry>,truncated:bool}
   #[derive(Debug)]pub(super) struct IndexNode{pub path:String,pub kind:NodeKind}
   enum ContentIdentityRejectReason{TypeRequired,UnregisteredType,LegacyDowngrade}
   fn record_type_reject(_:ContentIdentityRejectReason){}
   struct RootMount{disk_id:block::DiscId,seq:u32,index:Option<Box<BTreeMap<Vec<u8>,IndexRef>>>}
   static ROOTS:Mutex<Vec<RootMount>>=Mutex::new(Vec::new());
   static INDEX:Mutex<BTreeMap<String,trueos_fs::NodeRecordRef>>=Mutex::new(BTreeMap::new());
   static DISK:Mutex<Vec<u8>>=Mutex::new(Vec::new());
   static READ_CALLS:core::sync::atomic::AtomicUsize=core::sync::atomic::AtomicUsize::new(0);
   static FAIL_WRITE:core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);
   static WRITER:core::sync::atomic::AtomicBool=core::sync::atomic::AtomicBool::new(false);
   std::thread_local!{static THIS_WRITER:core::cell::Cell<bool>=const{core::cell::Cell::new(false)};}
   #[derive(Clone,Copy)]struct Placement{super_lba:u64,data_lba:u64,data_end_lba_exclusive:Option<u64>}
   struct KernelBlockIo;impl KernelBlockIo{fn new(_:block::DeviceHandle)->Self{Self}}
   impl trueos_fs::BlockIo for KernelBlockIo{
    type Error=block::Error;fn block_size(&self)->usize{512}fn block_count(&self)->u64{32768}
    async fn read_blocks(&self,lba:u64,blocks:usize)->Result<Vec<u8>,Self::Error>{READ_CALLS.fetch_add(1,core::sync::atomic::Ordering::SeqCst);let bytes=DISK.lock();let start=lba as usize*512;Ok(bytes.get(start..start+blocks*512).ok_or(block::Error::OutOfBounds)?.to_vec())}
    async fn write_blocks(&self,lba:u64,bytes:&[u8])->Result<(),Self::Error>{assert!(WRITER.load(core::sync::atomic::Ordering::SeqCst));if FAIL_WRITE.swap(false,core::sync::atomic::Ordering::SeqCst){return Err(block::Error::Io)}let mut data=DISK.lock();let start=lba as usize*512;data.get_mut(start..start+bytes.len()).ok_or(block::Error::OutOfBounds)?.copy_from_slice(bytes);Ok(())}
    async fn flush(&self)->Result<(),Self::Error>{Ok(())}
   }
   fn map_engine_err(error:trueos_fs::FsError<block::Error>)->block::Error{match error{trueos_fs::FsError::Device(e)=>e,trueos_fs::FsError::InvalidParam=>block::Error::InvalidParam,_=>block::Error::Corrupted}}
   async fn placement_for_io_async(_:block::DeviceHandle)->Result<Option<Placement>,block::Error>{Ok(Some(Placement{super_lba:0,data_lba:1,data_end_lba_exclusive:Some(32768)}))}
   async fn ensure_index_async(_:block::DeviceHandle,_:&Placement)->Result<(),block::Error>{assert!(!THIS_WRITER.get(),"index construction cannot recursively hold its own root lease");Ok(())}
   mod write_gate{use super::*;pub struct RootWriteLease;impl RootWriteLease{pub async fn acquire(_:block::DiscId)->Self{core::future::poll_fn(|cx|if WRITER.compare_exchange(false,true,core::sync::atomic::Ordering::SeqCst,core::sync::atomic::Ordering::SeqCst).is_ok(){THIS_WRITER.set(true);core::task::Poll::Ready(Self)}else{cx.waker().wake_by_ref();core::task::Poll::Pending}).await}}impl Drop for RootWriteLease{fn drop(&mut self){THIS_WRITER.set(false);WRITER.store(false,core::sync::atomic::Ordering::SeqCst);}}}
   #[derive(Clone,Copy,Debug)]struct IndexRef{entry_lba:u64,kind:trueos_fs::LogKind,content_type:ContentTypeId}
   fn refresh_index(){let snapshot=INDEX.lock().iter().map(|(path,node)|(path.as_bytes().to_vec(),IndexRef{entry_lba:node.entry_lba,kind:if node.kind==NodeKind::Directory{trueos_fs::LogKind::Directory}else{trueos_fs::LogKind::Put},content_type:node.content_type})).collect();ROOTS.lock()[0].index=Some(Box::new(snapshot));}
   fn indexed_removal_entry(_:block::DiscId,path:&str)->Result<Option<IndexRef>,block::Error>{assert!(THIS_WRITER.get(),"record lookup must hold this caller root lease");Ok(INDEX.lock().get(path).map(|r|IndexRef{entry_lba:r.entry_lba,kind:if r.kind==NodeKind::Directory{trueos_fs::LogKind::Directory}else{trueos_fs::LogKind::Put},content_type:r.content_type}))}
   fn validate_indexed_file_target(_:block::DiscId,path:&str,_:bool)->Result<bool,block::Error>{assert!(WRITER.load(core::sync::atomic::Ordering::SeqCst));if let Some((parent,_))=path.rsplit_once('/'){if INDEX.lock().get(parent).is_none_or(|node|node.kind!=NodeKind::Directory){return Err(block::Error::InvalidParam)}}Ok(true)}
   fn record_successful_content_commit(_:ContentTypeId,_:bool){}fn bump_root_cache_gen(_:block::DiscId){}fn file_record_cache_invalidate_path(_:block::DiscId,_:&str){}fn file_record_cache_insert(_:block::DiscId,_:&str,_:trueos_fs::FileRecordRef){}fn update_root_index_put(_:block::DiscId,path:&str,record:trueos_fs::FileRecordRef)->bool{INDEX.lock().insert(path.into(),record.into());refresh_index();true}fn invalidate_root_index(_:block::DiscId){}
   fn update_root_index_node(_:block::DiscId,path:&str,record:trueos_fs::NodeRecordRef)->bool{INDEX.lock().insert(path.into(),record);refresh_index();true}
   fn validate_indexed_directory_target(_:block::DiscId,path:&str)->Result<bool,CreateDirectoryError>{let index=INDEX.lock();if index.contains_key(path){return Err(CreateDirectoryError::AlreadyExists)}if let Some((parent,_))=path.rsplit_once('/') {match index.get(parent){None=>return Err(CreateDirectoryError::MissingParent),Some(n)if n.kind!=NodeKind::Directory=>return Err(CreateDirectoryError::ParentNotDirectory),_=>{}}}Ok(true)}
   fn file_record_cache_invalidate_prefix(_:block::DiscId,_:&str){}
   fn update_root_index_delete(_:block::DiscId,path:&str)->bool{INDEX.lock().remove(path);refresh_index();true}
   fn update_root_index_delete_tree(_:block::DiscId,path:&str)->bool{let prefix=format!("{path}/");INDEX.lock().retain(|name,_|name!=path&&!name.starts_with(&prefix));refresh_index();true}
   fn update_root_index_rename_tree(_:block::DiscId,moves:&[(String,String,IndexRef)])->bool{let changes:Vec<_>={let mut index=INDEX.lock();moves.iter().map(|(src,dst,_)|(dst.clone(),index.remove(src).unwrap())).collect()};for(dst,node)in changes{INDEX.lock().insert(dst,node);}refresh_index();true}
   // @KEY_HELPERS@
   #[path="@AUTHORIZED_SOURCE@"]pub(crate) mod authorized;
   #[path="@FILE_OBJECT_SOURCE@"]pub mod file_objects;
   #[cfg(test)]mod tests{
    use super::*;use file_objects::{Command,open,operate};const D:block::DeviceHandle=block::DeviceHandle(1);
    fn reset(){NODE_RECORD_CACHE.lock().clear();FILE_WRITE_STREAMS.lock().clear();for owner in [1,2,3,0x80000001,0x80000002]{file_objects::release_owner(owner);}crate::access_key_db::clear();crate::access_key_db::reset_epoch();let mut bytes=vec![0;32768*512];trueos_fs::write_blank_superblock(&mut bytes[..512]);*DISK.lock()=bytes;INDEX.lock().clear();*ROOTS.lock()=vec![RootMount{disk_id:D.id(),seq:1,index:Some(Box::new(BTreeMap::new()))}];FAIL_WRITE.store(false,core::sync::atomic::Ordering::SeqCst);assert!(!WRITER.load(core::sync::atomic::Ordering::SeqCst));}
    fn id(bytes:Vec<u8>)->u64{u64::from_le_bytes(bytes.try_into().unwrap())}
    fn call(owner:u32,op:u32,flags:u32,object:u64,arg:u64,payload:&[u8])->Result<Vec<u8>,i32>{crate::run(operate(owner,&Command{op,flags,object,arg,payload:payload.to_vec()}))}
    fn opened(owner:u32,path:&str,flags:u32)->u64{id(crate::run(open(owner,D,path,flags)).unwrap())}
    fn read(owner:u32,h:u64)->Vec<u8>{call(owner,2,0,h,1024,&[]).unwrap()}
    fn seek(owner:u32,h:u64,at:u64){assert_eq!(id(call(owner,4,0,h,at,&[]).unwrap()),at);}
    fn disk(path:&str)->Option<Vec<u8>>{crate::run(trueos_fs::read_file(&KernelBlockIo,&trueos_fs::FsParams{super_lba:0,data_lba:1,data_end_lba_exclusive:Some(32768)},path)).unwrap()}
    fn params()->trueos_fs::FsParams{trueos_fs::FsParams{super_lba:0,data_lba:1,data_end_lba_exclusive:Some(32768)}}
    fn remove(path:&str){crate::run(async{let _lease=write_gate::RootWriteLease::acquire(D.id()).await;let retained=file_objects::prepare_orphans(D,&params(),path,false).await.unwrap();assert!(trueos_fs::delete_file(&KernelBlockIo,&params(),path).await.unwrap());INDEX.lock().remove(path);refresh_index();file_objects::commit_orphans(retained);});}
    fn rename(src:&str,dst:&str){crate::run(async{let _lease=write_gate::RootWriteLease::acquire(D.id()).await;let retained=file_objects::prepare_orphans(D,&params(),dst,false).await.unwrap();let node=INDEX.lock()[src];let record=trueos_fs::FileRecordRef{file_id:node.file_id,entry_lba:node.entry_lba,data_lba:node.data_lba,data_len:node.data_len,content_type:node.content_type,record_key:node.record_key};assert!(trueos_fs::rename_file_at_record(&KernelBlockIo,&params(),src,dst,&record).await.unwrap());INDEX.lock().remove(src);INDEX.lock().insert(dst.into(),node);refresh_index();file_objects::commit_orphans(retained);file_objects::renamed(D,src,dst);});}
    #[test]fn full_file_semantics_and_identity(){reset();let h=opened(1,"file",1|2|16);assert_eq!(id(call(1,3,0,h,0,b"abcd").unwrap()),4);assert_eq!(disk("file").unwrap(),b"abcd");seek(1,h,1);call(1,3,0,h,0,b"XY").unwrap();assert_eq!(disk("file").unwrap(),b"aXYd");let duplicate=id(call(1,7,0,h,0,&[]).unwrap());assert_eq!(read(1,duplicate),b"d");assert!(read(1,h).is_empty());assert_eq!(call(2,2,0,h,1,&[]),Err(-8));let original_id=call(1,5,0,h,0,&[]).unwrap()[12..20].to_vec();rename("file","renamed");assert!(disk("file").is_none());seek(1,h,0);assert_eq!(read(1,h),b"aXYd");assert_eq!(call(1,5,0,h,0,&[]).unwrap()[12..20],original_id);call(1,8,0,h,0,&[]).unwrap();seek(1,duplicate,0);assert_eq!(read(1,duplicate),b"aXYd");}
    #[test]fn append_clone_locks_and_retirement(){reset();let a=opened(1,"log",1|4|16);let b=opened(2,"log",1|4);for n in 0..50{call(1,3,0,a,0,format!("A{n};").as_bytes()).unwrap();call(2,3,0,b,0,format!("B{n};").as_bytes()).unwrap();}let bytes=disk("log").unwrap();for n in 0..50{assert!(String::from_utf8_lossy(&bytes).contains(&format!("A{n};B{n};")));}call(1,9,1,a,0,&[]).unwrap();call(2,9,1,b,0,&[]).unwrap();assert_eq!(call(1,9,2,a,0,&[]),Err(-18));call(2,10,0,b,0,&[]).unwrap();call(1,9,2,a,0,&[]).unwrap();let d=id(call(1,7,0,a,0,&[]).unwrap());call(1,8,0,a,0,&[]).unwrap();assert_eq!(call(2,9,2,b,0,&[]),Err(-18));assert_eq!(file_objects::release_owner(1),1);call(2,9,2,b,0,&[]).unwrap();assert_eq!(call(1,2,0,d,2,&[]),Err(-8));}
    #[test]fn unlink_and_replace_retain_real_objects(){reset();let old=opened(1,"target",1|2|16);call(1,3,0,old,0,b"old").unwrap();let replacement=opened(2,"new",1|2|16);call(2,3,0,replacement,0,b"new").unwrap();rename("new","target");assert_eq!(disk("target").unwrap(),b"new");seek(1,old,0);assert_eq!(read(1,old),b"old");seek(1,old,0);call(1,3,0,old,0,b"OLD").unwrap();seek(1,old,0);assert_eq!(read(1,old),b"OLD");assert_eq!(disk("target").unwrap(),b"new");remove("target");assert!(disk("target").is_none());seek(2,replacement,0);assert_eq!(read(2,replacement),b"new");call(2,3,0,replacement,0,b"!").unwrap();assert!(disk("target").is_none());}
    #[test]fn create_new_truncate_sparse_and_failed_publish(){reset();let h=opened(1,"file",1|2|32);assert_eq!(crate::run(open(2,D,"file",2|32)),Err(-9));seek(1,h,5);call(1,3,0,h,0,b"x").unwrap();assert_eq!(disk("file").unwrap(),b"\0\0\0\0\0x");call(1,6,0,h,2,&[]).unwrap();assert_eq!(disk("file").unwrap(),b"\0\0");assert_eq!(id(call(1,4,1,h,0,&[]).unwrap()),6);FAIL_WRITE.store(true,core::sync::atomic::Ordering::SeqCst);assert!(call(1,3,0,h,0,b"bad").is_err());assert_eq!(disk("file").unwrap(),b"\0\0");assert_eq!(id(call(1,4,1,h,0,&[]).unwrap()),6);let _=opened(2,"file",2|8);assert!(disk("file").unwrap().is_empty());}
    #[test]fn live_external_write_and_positional_io(){reset();let h=opened(1,"file",1|2|16);call(1,3,0,h,0,b"abcdef").unwrap();let other=opened(2,"file",1|2);call(2,3,0,other,0,b"XYZ").unwrap();seek(1,h,0);assert_eq!(read(1,h),b"XYZdef");seek(1,h,5);assert_eq!(call(1,12,3,h,1,&[]).unwrap(),b"YZd");assert_eq!(id(call(1,4,1,h,0,&[]).unwrap()),5);call(1,13,0,h,2,b"@!").unwrap();assert_eq!(disk("file").unwrap(),b"XY@!ef");assert_eq!(id(call(1,4,1,h,0,&[]).unwrap()),5);}
    #[test]fn actual_concurrent_append_jobs_preserve_all_entries(){reset();let a=opened(1,"log",1|4|16);let b=opened(2,"log",1|4);let barrier=std::sync::Arc::new(std::sync::Barrier::new(2));let gate=barrier.clone();let first=std::thread::spawn(move||{gate.wait();for n in 0..100{call(1,3,0,a,0,format!("A{n:03};").as_bytes()).unwrap();}});let second=std::thread::spawn(move||{barrier.wait();for n in 0..100{call(2,3,0,b,0,format!("B{n:03};").as_bytes()).unwrap();}});first.join().unwrap();second.join().unwrap();let bytes=disk("log").unwrap();assert_eq!(bytes.len(),1000);let text=String::from_utf8(bytes).unwrap();for n in 0..100{assert_eq!(text.matches(&format!("A{n:03};")).count(),1);assert_eq!(text.matches(&format!("B{n:03};")).count(),1);}}
    #[test]fn access_modes_negative_seek_and_mount_epoch(){reset();let write=opened(1,"file",2|16);call(1,3,0,write,0,b"123").unwrap();assert_eq!(call(1,2,0,write,1,&[]),Err(-19));let read_only=opened(2,"file",1);assert_eq!(call(2,3,0,read_only,0,b"x"),Err(-19));assert_eq!(call(2,6,0,read_only,0,&[]),Err(-19));assert_eq!(call(2,4,1,read_only,(-1_i64)as u64,&[]),Err(-4));assert_eq!(id(call(2,4,1,read_only,0,&[]).unwrap()),0);ROOTS.lock()[0].seq=2;assert_eq!(call(2,2,0,read_only,1,&[]),Err(-8));call(2,8,0,read_only,0,&[]).unwrap();}
    fn key(value:u8)->RecordKey{RecordKey::Key(trueos_crypto::KeyRef::new(trueos_crypto::ProviderId::new([1;16]).unwrap(),trueos_crypto::KeyHandle::new([value;32]).unwrap()))}
    #[test]
    fn common_output_uses_ffa_for_native_creation_and_checked_binary_export() {
        reset();
        use authorized::{self as auth, Actor};
        const OWNER: u32 = 0x80000001;
        let actor = Actor::Vm(1, 1);
        let workspace_key = key(71);
        for directory in ["apps/demo", "apps/common"] {
            crate::run(auth::create_dir_all(Actor::Host, D, directory)).unwrap();
        }
        crate::run(stamp_directory_key_async(D, "apps/demo", workspace_key)).unwrap();
        crate::access_key_db::grant(1, workspace_key);
        let bytes: Vec<_> = (0..128 * 1024 + 17).map(|n| (n % 256) as u8).collect();
        let source = "apps/demo/image.bin";
        assert!(crate::run(auth::write(actor, D, source, &bytes, ContentTypeId::BLOB, true)).unwrap());
        assert_eq!(INDEX.lock()[source].record_key, workspace_key);

        // std/Tokio open + read/write: destination creation chooses its key.
        let input = opened(OWNER, source, 1);
        let output = opened(OWNER, "apps/common/native.bin", 1 | 2 | 16 | 32);
        assert_eq!(INDEX.lock()["apps/common/native.bin"].record_key, RecordKey::Ffa);
        loop {
            let chunk = call(OWNER, 2, 0, input, 64 * 1024, &[]).unwrap();
            if chunk.is_empty() { break; }
            call(OWNER, 3, 0, output, 0, &chunk).unwrap();
        }
        assert_eq!(INDEX.lock()["apps/common/native.bin"].record_key, RecordKey::Ffa);
        assert_eq!(crate::run(auth::read(Actor::Public, D, "apps/common/native.bin", bytes.len() as u64)).unwrap().unwrap(), bytes);

        // Codex's direct file tools use the checked, atomic destination writer.
        let destination = "apps/common/export.bin";
        let copied = crate::run(auth::read(actor, D, source, bytes.len() as u64)).unwrap().unwrap();
        assert!(crate::run(file_in_checked_with_type_policy_async(
            D, destination, &copied, ContentTypeId::BLOB, true, None,
            CheckedWriteTypePolicy::Retain, actor,
        )).unwrap());
        assert_eq!(INDEX.lock()[destination].record_key, RecordKey::Ffa);
        assert_eq!(crate::run(auth::read(Actor::Public, D, destination, bytes.len() as u64)).unwrap().unwrap(), bytes);
        assert_eq!(INDEX.lock()[source].record_key, workspace_key);
        assert_eq!(crate::run(auth::read(Actor::Public, D, source, bytes.len() as u64)), Err(block::Error::PermissionDenied));
        let visible = crate::run(auth::list(Actor::Public, D, "apps/common", 10)).unwrap().unwrap();
        assert!(visible.entries.iter().any(|entry| entry.name == "native.bin"));
        assert!(visible.entries.iter().any(|entry| entry.name == "export.bin"));
        assert_eq!(crate::run(file_in_checked_with_type_policy_async(
            D, destination, b"replacement", ContentTypeId::BLOB, true, None,
            CheckedWriteTypePolicy::Retain, actor,
        )), Err(CheckedWriteError::AlreadyExists));
        assert_eq!(crate::run(auth::read(Actor::Public, D, destination, bytes.len() as u64)).unwrap().unwrap(), bytes);
    }

    #[test]fn keyed_root_stamp_is_atomic_and_children_inherit(){reset();crate::run(create_directory_async(D,"apps")).unwrap();crate::run(create_directory_async(D,"apps/demo")).unwrap();let legacy=opened(1,"apps/demo/legacy",1|2|16);call(1,3,0,legacy,0,b"untouched").unwrap();let old_id=INDEX.lock()["apps/demo"].file_id;let old_leaf=INDEX.lock()["apps/demo/legacy"];FAIL_WRITE.store(true,core::sync::atomic::Ordering::SeqCst);assert!(crate::run(stamp_directory_key_async(D,"apps/demo",key(1))).is_err());assert_eq!(INDEX.lock()["apps/demo"].record_key,RecordKey::Ffa);assert_eq!(crate::run(stamp_directory_key_async(D,"apps/demo",key(1))),Ok(true));assert_eq!(INDEX.lock()["apps/demo"].file_id,old_id);assert_eq!(INDEX.lock()["apps/demo/legacy"],old_leaf);assert_eq!(disk("apps/demo/legacy").unwrap(),b"untouched");assert_eq!(crate::run(stamp_directory_key_async(D,"apps/demo",key(2))),Err(block::Error::NotSupported));crate::run(create_directory_new_async(D,"apps/demo/sub")).unwrap();assert_eq!(INDEX.lock()["apps/demo/sub"].record_key,key(1));let new=opened(1,"apps/demo/sub/new",1|2|16);call(1,3,0,new,0,b"new").unwrap();assert_eq!(INDEX.lock()["apps/demo/sub/new"].record_key,key(1));assert_eq!(crate::run(async{let _lease=write_gate::RootWriteLease::acquire(D.id()).await;inherited_record_key_under_lease(D,&params(),"apps/demo/sub/another").await}).unwrap(),key(1));}
    #[test]fn ancestor_key_protects_legacy_leaf_and_retained_objects(){reset();crate::run(create_directory_async(D,"apps")).unwrap();crate::run(create_directory_async(D,"apps/demo")).unwrap();let host=opened(1,"apps/demo/legacy",1|2|16);call(1,3,0,host,0,b"private").unwrap();crate::run(stamp_directory_key_async(D,"apps/demo",key(3))).unwrap();assert_eq!(crate::run(open(0x80000002,D,"apps/demo/legacy",1)),Err(-19));crate::access_key_db::grant(1,key(3));let user=opened(0x80000001,"apps/demo/legacy",1);assert_eq!(read(0x80000001,user),b"private");remove("apps/demo/legacy");crate::access_key_db::clear();seek(1,host,0);assert_eq!(read(1,host),b"private");assert_eq!(call(0x80000001,2,0,user,5,&[]),Err(-19));call(0x80000001,8,0,user,0,&[]).unwrap();}
    #[test]fn actors_enforce_metadata_reads_writes_mkdir_and_filtered_listing(){
     reset();use authorized::{self as auth,Actor};crate::run(auth::create_dir_all(Actor::Host,D,"apps/demo")).unwrap();crate::run(auth::write(Actor::Host,D,"apps/demo/old",b"secret",ContentTypeId::BLOB,true)).unwrap();crate::run(auth::create_dir_all(Actor::Host,D,"apps/demo/legacy-dir")).unwrap();crate::run(stamp_directory_key_async(D,"apps/demo",key(4))).unwrap();crate::access_key_db::grant(1,key(4));
     for actor in [Actor::Public,Actor::Vm(2,1)]{assert_eq!(crate::run(auth::read(actor,D,"apps/demo/old",100)),Err(block::Error::PermissionDenied));assert!(matches!(crate::run(auth::node_info(actor,D,"apps/demo/old")),Err(block::Error::PermissionDenied)));assert_eq!(crate::run(auth::write(actor,D,"apps/demo/old",b"attack",ContentTypeId::BLOB,true)),Err(block::Error::PermissionDenied));assert!(matches!(crate::run(auth::create_dir(actor,D,"apps/demo/sub",false)),Err(CreateDirectoryError::Device(block::Error::PermissionDenied))));assert!(crate::run(auth::list(actor,D,"apps",10)).unwrap().unwrap().entries.is_empty());}
     assert_eq!(disk("apps/demo/old").unwrap(),b"secret");crate::run(auth::create_dir_all(Actor::Vm(1,1),D,"apps/demo/sub/deep")).unwrap();crate::run(auth::write(Actor::Vm(1,1),D,"apps/demo/sub/deep/new",b"new",ContentTypeId::BLOB,true)).unwrap();assert_eq!(INDEX.lock()["apps/demo/sub/deep/new"].record_key,key(4));crate::run(auth::write(Actor::Vm(1,1),D,"apps/demo/legacy-dir/fresh",b"new",ContentTypeId::BLOB,true)).unwrap();assert_eq!(INDEX.lock()["apps/demo/legacy-dir"].record_key,RecordKey::Ffa);assert_eq!(INDEX.lock()["apps/demo/legacy-dir/fresh"].record_key,key(4));assert_eq!(crate::run(auth::read(Actor::Vm(1,1),D,"apps/demo/old",100)).unwrap().unwrap(),b"secret");let mut out=[0;3];assert_eq!(crate::run(auth::read_range(Actor::Vm(1,1),D,"apps/demo/old",1,&mut out)),Ok(Some(3)));assert_eq!(&out,b"ecr");let mut phases=Vec::new();assert_eq!(crate::run(auth::read_range_observed(Actor::Vm(1,1),D,"apps/demo/old",0,&mut out,|phase|phases.push(phase))),Ok(Some(3)));assert_eq!(phases,vec![ReadRangePhase::Placement,ReadRangePhase::Index,ReadRangePhase::Read]);crate::run(auth::write(Actor::Public,D,"public",b"free",ContentTypeId::BLOB,true)).unwrap();assert_eq!(crate::run(auth::read(Actor::Public,D,"public",100)).unwrap().unwrap(),b"free");let snapshot=crate::run(auth::index_snapshot(Actor::Public,D)).unwrap().unwrap();assert!(snapshot.iter().all(|entry|!entry.path.starts_with("apps/demo")));
    }
    #[test]
    fn archive_preflight_handles_missing_directories_and_checks_existing_keys() {
        reset();
        use authorized::{self as auth, Actor};

        let actor = Actor::Vm(1, 1);
        assert_eq!(crate::run(auth::create_dir_all(actor, D, "apps/demo")), Ok(true));
        let path = "apps/demo/extracted/nested/member";
        assert_eq!(crate::run(auth::restore_destination_content_type(actor, D, path)), Ok(None));
        assert_eq!(crate::run(auth::create_dir_all(actor, D, "apps/demo/extracted/nested")), Ok(true));
        let payload = vec![0x5a; 150_123];
        assert_eq!(
            crate::run(auth::write(actor, D, path, &payload, ContentTypeId::LZ4, false)),
            Ok(true)
        );
        assert_eq!(disk(path).unwrap(), payload);
        assert_eq!(
            crate::run(auth::restore_destination_content_type(actor, D, path)),
            Ok(Some(ContentTypeId::LZ4))
        );

        crate::run(stamp_directory_key_async(D, "apps/demo", key(4))).unwrap();
        for path in [path, "apps/demo/absent/member"] {
            assert_eq!(
                crate::run(auth::restore_destination_content_type(actor, D, path)),
                Err(block::Error::PermissionDenied)
            );
        }
    }

    #[test]fn recursive_removal_and_both_move_endpoints_are_authorized(){
     reset();use authorized::{self as auth,Actor};for app in ["apps/demo","apps/other"]{crate::run(auth::create_dir_all(Actor::Host,D,app)).unwrap();}crate::run(auth::write(Actor::Host,D,"apps/demo/legacy",b"private",ContentTypeId::BLOB,true)).unwrap();crate::run(stamp_directory_key_async(D,"apps/demo",key(5))).unwrap();crate::run(stamp_directory_key_async(D,"apps/other",key(6))).unwrap();crate::access_key_db::grant(1,key(5));crate::run(auth::write(Actor::Host,D,"apps/other/target",b"other",ContentTypeId::BLOB,true)).unwrap();
     assert!(matches!(crate::run(auth::remove(Actor::Vm(1,1),D,"apps",None)),Err(RemoveNodeError::Device(block::Error::PermissionDenied))));assert_eq!(crate::run(auth::rename(Actor::Vm(1,1),D,"apps/demo/legacy","apps/other/target",true,false)),Err(block::Error::PermissionDenied));assert_eq!(crate::run(auth::rename(Actor::Vm(1,1),D,"apps/demo/legacy","public",false,false)),Err(block::Error::PermissionDenied));assert_eq!(disk("apps/other/target").unwrap(),b"other");assert_eq!(crate::run(auth::rename(Actor::Vm(1,1),D,"apps/demo/legacy","apps/demo/moved",false,false)),Ok(true));assert_eq!(crate::run(auth::rename(Actor::Vm(1,1),D,"apps/demo","demo-moved",false,true)),Ok(true));assert_eq!(crate::run(auth::read(Actor::Public,D,"demo-moved/moved",100)),Err(block::Error::PermissionDenied));assert_eq!(crate::run(auth::read(Actor::Vm(1,1),D,"demo-moved/moved",100)).unwrap().unwrap(),b"private");assert_eq!(crate::run(auth::remove(Actor::Vm(1,1),D,"demo-moved",None)),Ok(true));assert!(disk("demo-moved/moved").is_none());assert_eq!(disk("apps/other/target").unwrap(),b"other");
    }
    #[test]fn private_path_assertion_and_cached_snapshot_keep_captured_identity(){
     reset();use authorized::{self as auth,Actor};crate::run(auth::create_dir_all(Actor::Host,D,"apps/demo")).unwrap();assert_eq!(crate::run(auth::assert_private_path(Actor::Vm(1,1),D,"apps/demo/auth.json")),Err(block::Error::PermissionDenied));crate::run(stamp_directory_key_async(D,"apps/demo",key(7))).unwrap();crate::access_key_db::grant(1,key(7));assert_eq!(crate::run(auth::assert_private_path(Actor::Vm(1,1),D,"apps/demo/auth.json")),Ok(()));for path in ["apps/demo-other/auth.json","apps/demo/../other/auth.json","public"]{assert!(crate::run(auth::assert_private_path(Actor::Vm(1,1),D,path)).is_err());}assert_eq!(crate::run(auth::assert_private_path(Actor::Public,D,"apps/demo/auth.json")),Err(block::Error::PermissionDenied));crate::run(auth::write(Actor::Vm(1,1),D,"apps/demo/auth.json",b"token",ContentTypeId::BLOB,true)).unwrap();let(bytes,keys)=crate::run(auth::read_snapshot(Actor::Vm(1,1),D,"apps/demo/auth.json",100)).unwrap().unwrap();assert_eq!(bytes,b"token");assert_eq!(crate::run(auth::remove(Actor::Vm(1,1),D,"apps/demo/auth.json",Some(NodeKind::File))),Ok(true));crate::access_key_db::clear();assert_eq!(auth::authorize_keys(Actor::Vm(1,1),&keys),Err(block::Error::PermissionDenied));assert_eq!(auth::authorize_keys(Actor::Public,&keys),Err(block::Error::PermissionDenied));assert_eq!(auth::authorize_keys(Actor::Host,&keys),Ok(()));
    }
    #[test]fn profiles_catalog_master_key_and_ancestor_changes_are_host_only(){
     reset();use authorized::{self as auth,Actor};for path in ["users/configuration.redb","users/profile.cry","trueos/uncrypted.blob","trueos/cry-key.tpm","trueos/users-ever-persisted"]{crate::run(auth::write(Actor::Host,D,path,b"host-secret",ContentTypeId::BLOB,true)).unwrap();for actor in [Actor::Vm(1,1),Actor::Public]{assert_eq!(crate::run(auth::read(actor,D,path,100)),Err(block::Error::PermissionDenied));assert_eq!(crate::run(auth::write(actor,D,path,b"attack",ContentTypeId::BLOB,true)),Err(block::Error::PermissionDenied));assert!(matches!(crate::run(auth::remove(actor,D,path,None)),Err(RemoveNodeError::Device(block::Error::PermissionDenied))));assert_eq!(crate::run(open(0x80000001,D,path,1)),Err(-19));}}
     for path in ["users","trueos"]{assert!(matches!(crate::run(auth::remove(Actor::Public,D,path,None)),Err(RemoveNodeError::Device(block::Error::PermissionDenied))));assert_eq!(crate::run(auth::rename(Actor::Public,D,path,"moved",false,true)),Err(block::Error::PermissionDenied));}assert!(crate::run(auth::list(Actor::Public,D,"trueos",10)).unwrap().unwrap().entries.is_empty());assert!(crate::run(auth::index_snapshot(Actor::Public,D)).unwrap().unwrap().iter().all(|node|!node.path.starts_with("users")&&!node.path.ends_with(".blob")&&!node.path.ends_with("users-ever-persisted")));assert_eq!(disk("users/configuration.redb").unwrap(),b"host-secret");
    }
    #[test]fn conditional_and_streamed_writes_authorize_at_publication(){
     reset();use authorized::{self as auth,Actor};use sha2::{Digest,Sha256};crate::run(auth::create_dir_all(Actor::Host,D,"apps/demo")).unwrap();crate::run(stamp_directory_key_async(D,"apps/demo",key(8))).unwrap();crate::access_key_db::grant(1,key(8));assert_eq!(crate::run(auth::write_checked(Actor::Vm(1,1),D,"apps/demo/state",b"old",ContentTypeId::BLOB,true,None,false,false)),Ok(true));let file_id=INDEX.lock()["apps/demo/state"].file_id;let expected: [u8;32]=Sha256::digest(b"old").into();assert_eq!(crate::run(auth::write_checked(Actor::Vm(2,1),D,"apps/demo/state",b"bad",ContentTypeId::BLOB,false,Some(expected),false,false)),Err(CheckedWriteError::Device(block::Error::PermissionDenied)));assert_eq!(crate::run(auth::write_checked(Actor::Vm(1,1),D,"apps/demo/state",b"new",ContentTypeId::BLOB,false,Some(expected),false,false)),Ok(true));assert_eq!(INDEX.lock()["apps/demo/state"].file_id,file_id);assert_eq!(crate::run(auth::write_checked(Actor::Vm(1,1),D,"apps/demo/state",b"bad",ContentTypeId::BLOB,false,Some(expected),false,false)),Err(CheckedWriteError::Conflict));let handle=crate::run(auth::write_begin(Actor::Vm(1,1),D,"apps/demo/state",6,ContentTypeId::BLOB,true)).unwrap().unwrap();crate::run(file_write_chunk_async(handle,b"first")).unwrap();crate::access_key_db::clear();assert_eq!(crate::run(file_write_finish_async(handle)),Err(block::Error::PermissionDenied));assert!(!WRITER.load(Ordering::SeqCst));assert_eq!(disk("apps/demo/state").unwrap(),b"new");crate::access_key_db::grant(1,key(8));let handle=crate::run(auth::write_begin(Actor::Vm(1,1),D,"apps/demo/state",3,ContentTypeId::BLOB,true)).unwrap().unwrap();crate::run(file_write_chunk_async(handle,b"yes")).unwrap();crate::run(file_write_finish_async(handle)).unwrap();assert_eq!(disk("apps/demo/state").unwrap(),b"yes");assert_eq!(INDEX.lock()["apps/demo/state"].file_id,file_id);
    }

    #[test]
    fn gna_enrollment_is_host_only_and_replaced_atomically() {
        reset();
        use authorized::{self as auth, Actor};
        let path = auth::GNA_ENROLLMENT_PATH;
        assert!(crate::run(auth::open_read(Actor::Host, D, path)).unwrap().is_none());
        assert_eq!(crate::run(auth::create_dir_all(Actor::Host, D, "trueos")), Ok(true));
        let publish = |bytes| {
            crate::run(file_in_checked_with_type_policy_async(
                D, path, bytes, ContentTypeId::BLOB, false, None,
                CheckedWriteTypePolicy::Retain, Actor::Host,
            ))
        };
        assert_eq!(publish(b"first template"), Ok(true));
        let previous = crate::run(auth::open_read(Actor::Host, D, path)).unwrap().unwrap();
        FAIL_WRITE.store(true, Ordering::SeqCst);
        assert_eq!(publish(b"failed replacement"), Err(CheckedWriteError::Device(block::Error::Io)));
        assert_eq!(disk(path).as_deref(), Some(&b"first template"[..]));
        assert_eq!(publish(b"new template"), Ok(true));
        assert_eq!(disk(path).as_deref(), Some(&b"new template"[..]));
        let mut original = [0; 14];
        assert_eq!(crate::run(file_read_handle_range_async(previous, 0, &mut original)), Ok(Some(14)));
        assert_eq!(&original, b"first template");
        for actor in [Actor::Public, Actor::Vm(1, 1)] {
            assert!(matches!(crate::run(auth::open_read(actor, D, path)), Err(block::Error::PermissionDenied)));
            assert_eq!(crate::run(auth::write(actor, D, path, b"guest", ContentTypeId::BLOB, true)),
                       Err(block::Error::PermissionDenied));
            assert_eq!(crate::run(auth::rename(actor, D, "trueos", "moved", false, true)),
                       Err(block::Error::PermissionDenied));
            assert!(crate::run(auth::list(actor, D, "trueos", 10)).unwrap().unwrap().entries.is_empty());
        }
    }

    #[test]fn pinned_reads_selection_and_json_keep_authorized_view(){
     reset();use authorized::{self as auth,Actor};crate::run(auth::create_dir_all(Actor::Host,D,"apps/demo")).unwrap();crate::run(stamp_directory_key_async(D,"apps/demo",key(9))).unwrap();crate::access_key_db::grant(1,key(9));crate::run(auth::write(Actor::Vm(1,1),D,"apps/demo/text",b"private",ContentTypeId::UTF8_TEXT,false)).unwrap();crate::run(auth::write(Actor::Public,D,"public",b"open",ContentTypeId::UTF8_TEXT,false)).unwrap();assert!(matches!(crate::run(auth::open_read(Actor::Public,D,"apps/demo/text")),Err(block::Error::PermissionDenied)));let handle=crate::run(auth::open_read(Actor::Vm(1,1),D,"apps/demo/text")).unwrap().unwrap();crate::run(auth::write(Actor::Vm(1,1),D,"apps/demo/text",b"changed",ContentTypeId::UTF8_TEXT,false)).unwrap();let mut bytes=[0;8];assert_eq!(crate::run(file_read_handle_range_async(handle,0,&mut bytes)),Ok(Some(7)));assert_eq!(&bytes[..7],b"private");crate::access_key_db::reuse_slot();assert_eq!(crate::run(file_read_handle_range_async(handle,0,&mut bytes)),Err(block::Error::PermissionDenied));crate::access_key_db::reset_epoch();assert_eq!(crate::run(auth::select(Actor::Public,D,"",ContentTypeId::UTF8_TEXT,8)).unwrap().files,vec![String::from("public")]);assert_eq!(crate::run(auth::select(Actor::Vm(1,1),D,"apps/demo",ContentTypeId::UTF8_TEXT,8)).unwrap().files,vec![String::from("text")]);let public=crate::run(auth::json_all(Actor::Public,D,100)).unwrap().unwrap();assert!(public.contains("public"));assert!(!public.contains("demo"));let owner=crate::run(auth::json_all(Actor::Vm(1,1),D,100)).unwrap().unwrap();assert!(owner.contains("apps/demo/text"));assert!(owner.contains("\"kind\":\"key\""));
    }
    #[test]fn reused_vm_slot_rejects_old_actor_even_for_ffa_and_open_handles(){
     reset();use authorized::{self as auth,Actor};let actor=auth::actor_for_vm(1).unwrap();crate::run(auth::write(Actor::Public,D,"public",b"old",ContentTypeId::BLOB,true)).unwrap();let handle=opened(0x80000001,"public",1|2);let snapshot=crate::run(auth::read_snapshot(actor,D,"public",100)).unwrap().unwrap();assert!(snapshot.1.is_empty());crate::access_key_db::reuse_slot();assert_eq!(auth::authorize_keys(actor,&snapshot.1),Err(block::Error::PermissionDenied));assert_eq!(crate::run(auth::read(actor,D,"public",100)),Err(block::Error::PermissionDenied));assert_eq!(crate::run(auth::write(actor,D,"public",b"old-job",ContentTypeId::BLOB,true)),Err(block::Error::PermissionDenied));assert_eq!(crate::run(auth::create_dir_all(actor,D,"")),Err(block::Error::PermissionDenied));assert_eq!(call(0x80000001,2,0,handle,3,&[]),Err(-19));assert_eq!(crate::run(auth::read(auth::actor_for_vm(1).unwrap(),D,"public",100)).unwrap().unwrap(),b"old");file_objects::release_owner(0x80000001);
    }
    #[test]fn filtered_directory_and_tree_budgets_bound_real_record_reads(){
     reset();use authorized::{self as auth,Actor};
     for dir in ["apps/private","apps/public"]{crate::run(auth::create_dir_all(Actor::Host,D,dir)).unwrap();}
     for n in 0..100{for dir in ["private","public"]{crate::run(auth::write(Actor::Host,D,&format!("apps/{dir}/f{n:03}"),b"data",ContentTypeId::BLOB,true)).unwrap();}}
     crate::run(auth::write(Actor::Host,D,"z-last",b"root file",ContentTypeId::BLOB,true)).unwrap();
     // Leaves are deliberately old FFA records: the keyed ancestor, rather
     // than a conveniently matching key on every file, must hide this tree.
     crate::run(stamp_directory_key_async(D,"apps/private",key(41))).unwrap();
     NODE_RECORD_CACHE.lock().clear();READ_CALLS.store(0,Ordering::SeqCst);
     let(nodes,truncated)=crate::run(auth::index_snapshot_limited(Actor::Public,D,4)).unwrap().unwrap();
     assert!(truncated);assert_eq!(nodes.iter().map(|node|node.path.as_str()).collect::<Vec<_>>(),vec!["apps","z-last","apps/public","apps/public/f000"]);
     assert_eq!(READ_CALLS.load(Ordering::SeqCst),6,"four visible paths plus one lookahead and one denied root; no hidden leaf reads");
     NODE_RECORD_CACHE.lock().clear();READ_CALLS.store(0,Ordering::SeqCst);
     let html=crate::run(super::super::fs_html::html_browser_tree_async(D,4,1)).unwrap().unwrap();
     assert!(html.contains("z-last"));assert!(html.contains("apps/public/f000"));assert!(!html.contains("private"));assert!(html.contains("<li>...</li>"));assert_eq!(html.matches("data-label=").count(),4);
     assert_eq!(READ_CALLS.load(Ordering::SeqCst),6,"actual HTML renderer supplies its budget before metadata authorization");
     NODE_RECORD_CACHE.lock().clear();READ_CALLS.store(0,Ordering::SeqCst);
     let listing=crate::run(auth::list(Actor::Public,D,"apps/public",8)).unwrap().unwrap();
     assert_eq!(listing.entries.len(),8);assert!(listing.truncated);assert_eq!(READ_CALLS.load(Ordering::SeqCst),11,"two ancestors once plus nine candidate leaves");
     NODE_RECORD_CACHE.lock().clear();READ_CALLS.store(0,Ordering::SeqCst);
     let json=crate::run(auth::json_all(Actor::Public,D,4)).unwrap().unwrap();
     assert!(json.contains("\"truncated\":true"));assert!(json.contains("z-last"));assert!(!json.contains("private"));assert_eq!(READ_CALLS.load(Ordering::SeqCst),6,"JSON reuses authorized records and stops before remaining headers");
     NODE_RECORD_CACHE.lock().clear();READ_CALLS.store(0,Ordering::SeqCst);
     let nodes=crate::run(auth::index_snapshot(Actor::Public,D)).unwrap().unwrap();
     assert_eq!(nodes.len(),103);assert!(nodes.iter().all(|node|!node.path.contains("private")));
     assert_eq!(READ_CALLS.load(Ordering::SeqCst),104,"each visible record and denied root read once, without rereading ancestors per leaf");
    }
    #[test]fn listing_cache_does_not_survive_publication_or_grant_changes(){
     reset();use authorized::{self as auth,Actor};crate::run(auth::create_dir_all(Actor::Host,D,"apps/demo")).unwrap();
     crate::run(auth::write(Actor::Host,D,"apps/demo/legacy",b"secret",ContentTypeId::BLOB,true)).unwrap();
     assert!(crate::run(auth::index_snapshot_limited(Actor::Public,D,8)).unwrap().unwrap().0.iter().any(|node|node.path.ends_with("legacy")));
     crate::run(stamp_directory_key_async(D,"apps/demo",key(42))).unwrap();
     let public=crate::run(auth::index_snapshot_limited(Actor::Public,D,8)).unwrap().unwrap();assert!(!public.1);assert_eq!(public.0.len(),1);
     crate::access_key_db::grant(1,key(42));assert_eq!(crate::run(auth::index_snapshot_limited(Actor::Vm(1,1),D,8)).unwrap().unwrap().0.len(),3);
     crate::access_key_db::clear();assert_eq!(crate::run(auth::index_snapshot_limited(Actor::Vm(1,1),D,8)).unwrap().unwrap().0.len(),1);
     crate::access_key_db::reuse_slot();assert!(matches!(crate::run(auth::index_snapshot_limited(Actor::Vm(1,1),D,8)),Err(block::Error::PermissionDenied)));
    }
    #[test]fn repeated_native_operations_reuse_headers_and_recheck_authority(){
     reset();use authorized::{self as auth,Actor};
     let dir="apps/demo/.codex/plugins/cache/catalog/skills/tool";
     let path=format!("{dir}/SKILL.md");
     crate::run(auth::create_dir_all(Actor::Host,D,dir)).unwrap();
     crate::run(auth::write(Actor::Host,D,&path,b"skill",ContentTypeId::BLOB,true)).unwrap();
     crate::run(stamp_directory_key_async(D,"apps/demo",key(43))).unwrap();
     crate::access_key_db::grant(1,key(43));let actor=Actor::Vm(1,1);let owner=0x80000001;
     let handle=opened(owner,&path,1);crate::run(auth::node_info(actor,D,&path)).unwrap().unwrap();
     READ_CALLS.store(0,Ordering::SeqCst);
     for _ in 0..20{assert_eq!(crate::run(auth::node_info(actor,D,&path)).unwrap().unwrap().data_len,5);}
     let metadata_reads=READ_CALLS.load(Ordering::SeqCst);
     READ_CALLS.store(0,Ordering::SeqCst);
     for _ in 0..20{assert_eq!(crate::run(auth::list(actor,D,dir,8)).unwrap().unwrap().entries.len(),1);}
     let listing_reads=READ_CALLS.load(Ordering::SeqCst);
     READ_CALLS.store(0,Ordering::SeqCst);
     for _ in 0..20{call(owner,5,0,handle,0,&[]).unwrap();seek(owner,handle,0);assert_eq!(call(owner,12,5,handle,0,&[]).unwrap(),b"skill");}
     let object_reads=READ_CALLS.load(Ordering::SeqCst);
     let measured=(metadata_reads,listing_reads,object_reads);
     // The two reads per positional operation validate its record and fetch its
     // payload. Metadata authorization still executes for every cached header.
     assert_eq!(measured,(0,0,40),"physical reads for 20 warm native metadata, listing, and object cycles at path depth 9");
     crate::access_key_db::clear();READ_CALLS.store(0,Ordering::SeqCst);
     assert_eq!(crate::run(auth::node_info(actor,D,&path)),Err(block::Error::PermissionDenied));
     assert!(matches!(crate::run(auth::list(actor,D,dir,8)),Err(block::Error::PermissionDenied)));
     assert_eq!(call(owner,12,5,handle,0,&[]),Err(-19));
     assert_eq!(READ_CALLS.load(Ordering::SeqCst),0,"grant revocation is checked on cache hits");
     crate::access_key_db::grant(1,key(43));crate::access_key_db::reuse_slot();
     assert_eq!(crate::run(auth::node_info(actor,D,&path)),Err(block::Error::PermissionDenied));
     assert_eq!(call(owner,12,5,handle,0,&[]),Err(-19));
    }
    #[test]fn under_lease_cache_follows_current_revision_mount_and_replay_fallback(){
     reset();use authorized::{self as auth,Actor};
     crate::run(auth::write(Actor::Host,D,"file",b"old",ContentTypeId::BLOB,true)).unwrap();
     let old=crate::run(auth::node_info(Actor::Host,D,"file")).unwrap().unwrap();
     crate::run(auth::write(Actor::Host,D,"file",b"replacement",ContentTypeId::BLOB,true)).unwrap();
     let current=crate::run(auth::node_info(Actor::Host,D,"file")).unwrap().unwrap();
     assert_ne!(old.revision,current.revision);assert_eq!(current.data_len,11);
     crate::run(auth::remove(Actor::Host,D,"file",Some(NodeKind::File))).unwrap();
     assert_eq!(crate::run(auth::node_info(Actor::Host,D,"file")).unwrap(),None);
     crate::run(auth::write(Actor::Host,D,"file",b"fresh",ContentTypeId::BLOB,true)).unwrap();
     let record=INDEX.lock()["file"];let mut stale=record;stale.data_len=999;
     node_record_cache_insert(D.id(),1,stale);ROOTS.lock()[0].seq=2;
     READ_CALLS.store(0,Ordering::SeqCst);
     assert_eq!(crate::run(auth::node_info(Actor::Host,D,"file")).unwrap().unwrap().data_len,5);
     assert_eq!(READ_CALLS.load(Ordering::SeqCst),1,"new mount ignores old incarnation at the same physical revision");
     // A late completion from the retired mount cannot replace the new key.
     node_record_cache_insert(D.id(),1,stale);READ_CALLS.store(0,Ordering::SeqCst);
     assert_eq!(crate::run(auth::node_info(Actor::Host,D,"file")).unwrap().unwrap().data_len,5);
     assert_eq!(READ_CALLS.load(Ordering::SeqCst),0);
     ROOTS.lock()[0].index=None;READ_CALLS.store(0,Ordering::SeqCst);
     let replayed=crate::run(async{let _lease=write_gate::RootWriteLease::acquire(D.id()).await;node_record_under_lease(D,&params(),"file").await}).unwrap();
     assert_eq!(replayed,Some(record));assert!(READ_CALLS.load(Ordering::SeqCst)>0,"missing index still replays storage under the existing lease");
     refresh_index();
    }
    #[test]fn reserved_path_admission_does_not_wait_for_busy_root_or_read_disk(){
     reset();use authorized::{self as auth,Actor};let reads=READ_CALLS.load(Ordering::SeqCst);
     crate::run(async{let _lease=write_gate::RootWriteLease::acquire(D.id()).await;
      assert_eq!(auth::node_info(Actor::Public,D,"users/dummy").await,Err(block::Error::PermissionDenied));
      assert_eq!(auth::read(Actor::Public,D,"users/dummy",10).await,Err(block::Error::PermissionDenied));
      assert!(matches!(auth::open_read(Actor::Public,D,"users/dummy").await,Err(block::Error::PermissionDenied)));
      let mut bytes=[0;4];assert_eq!(auth::read_range(Actor::Public,D,"users/dummy",0,&mut bytes).await,Err(block::Error::PermissionDenied));
      assert!(matches!(auth::list(Actor::Public,D,"users",4).await,Err(block::Error::PermissionDenied)));
     });assert_eq!(READ_CALLS.load(Ordering::SeqCst),reads);
    }
    fn keyed_file(path:&str,record_key:RecordKey){assert!(crate::run(file_in_with_metadata_async_for_actor(D,path,b"policy",ContentTypeId::BLOB,record_key,true,authorized::Actor::Host)).unwrap());}
    #[test]fn trusted_nested_legacy_sqlite_adoption_preserves_ids_and_private_ancestor(){
     reset();use authorized::{self as auth,Actor};let old="apps/common/sqlite-service/codex";let parent="apps/demo/.codex/sqlite-service";let next="apps/demo/.codex/sqlite-service/codex";crate::run(auth::create_dir_all(Actor::Host,D,old)).unwrap();crate::run(auth::write(Actor::Host,D,&format!("{old}/state.sqlite"),b"database-image",ContentTypeId::BLOB,true)).unwrap();let old_dir=INDEX.lock()[old];let old_file=INDEX.lock()[&format!("{old}/state.sqlite")];assert_eq!(old_file.record_key,RecordKey::Ffa);crate::run(auth::create_dir_all(Actor::Host,D,parent)).unwrap();crate::run(stamp_directory_key_async(D,"apps/demo",key(57))).unwrap();crate::run(stamp_directory_record_key_async(D,old,key(57))).unwrap();assert_eq!(INDEX.lock()[old].file_id,old_dir.file_id);assert_eq!(INDEX.lock()[&format!("{old}/state.sqlite")],old_file);assert_eq!(crate::run(auth::read(Actor::Public,D,&format!("{old}/state.sqlite"),100)),Err(block::Error::PermissionDenied));assert_eq!(crate::run(stamp_directory_record_key_async(D,old,key(58))),Err(block::Error::NotSupported));crate::run(auth::create_dir(Actor::Host,D,next,true)).unwrap();assert_eq!(crate::run(auth::rename(Actor::Host,D,old,next,false,true)),Ok(false));assert_eq!(disk(&format!("{old}/state.sqlite")).unwrap(),b"database-image");crate::run(auth::remove(Actor::Host,D,next,Some(NodeKind::Directory))).unwrap();assert_eq!(crate::run(auth::rename(Actor::Host,D,old,next,false,true)),Ok(true));assert_eq!(INDEX.lock()[next].file_id,old_dir.file_id);assert_eq!(INDEX.lock()[&format!("{next}/state.sqlite")].file_id,old_file.file_id);assert_eq!(disk(&format!("{next}/state.sqlite")).unwrap(),b"database-image");assert_eq!(crate::run(auth::read(Actor::Public,D,&format!("{next}/state.sqlite"),100)),Err(block::Error::PermissionDenied));crate::access_key_db::grant(1,key(57));assert_eq!(crate::run(auth::read(Actor::Vm(1,1),D,&format!("{next}/state.sqlite"),100)).unwrap().unwrap(),b"database-image");
    }
    #[test]fn access_equivalence_accepts_legacy_ffa_beneath_same_owned_root(){
     reset();crate::run(authorized::create_dir_all(authorized::Actor::Host,D,"apps/demo/legacy-dir")).unwrap();let old=opened(1,"apps/demo/legacy-dir/old",1|2|16);assert_eq!(INDEX.lock()["apps/demo/legacy-dir/old"].record_key,RecordKey::Ffa);crate::run(stamp_directory_key_async(D,"apps/demo",key(51))).unwrap();crate::access_key_db::grant(1,key(51));let owner=0x80000001;let source=opened(owner,"apps/demo/legacy-dir/old",1);let staged=opened(owner,"apps/demo/legacy-dir/staged",1|2|16);assert_eq!(INDEX.lock()["apps/demo/legacy-dir/staged"].record_key,key(51));assert_eq!(id(call(owner,15,0,staged,source,&[]).unwrap()),1);assert_eq!(INDEX.lock()["apps/demo/legacy-dir/old"].record_key,RecordKey::Ffa);assert_eq!(call(owner,15,0,staged,old,&[]),Err(-8));crate::access_key_db::clear();assert_eq!(call(owner,15,0,staged,source,&[]),Err(-19));
    }
    #[test]fn access_equivalence_rejects_same_leaf_with_different_ancestor_requirements(){
     reset();for(app,k)in[("apps/left",key(52)),("apps/right",key(53))]{crate::run(authorized::create_dir_all(authorized::Actor::Host,D,app)).unwrap();crate::run(stamp_directory_key_async(D,app,k)).unwrap();crate::access_key_db::grant(1,k);}crate::access_key_db::grant(1,key(54));keyed_file("apps/left/file",key(54));keyed_file("apps/right/file",key(54));let a=opened(0x80000001,"apps/left/file",1);let b=opened(0x80000001,"apps/right/file",1);{let index=INDEX.lock();assert_eq!(index["apps/left/file"].record_key,index["apps/right/file"].record_key);}assert_eq!(id(call(0x80000001,15,0,a,b,&[]).unwrap()),0);rename("apps/left/file","apps/right/moved");let current=opened(0x80000001,"apps/right/moved",1);assert_eq!(id(call(0x80000001,15,0,current,b,&[]).unwrap()),1);assert_eq!(id(call(0x80000001,15,0,a,b,&[]).unwrap()),0,"old handle retains its extra captured ancestor requirement");
    }
    #[test]fn access_equivalence_retains_orphan_policy_across_path_replacement_and_epoch_retirement(){
     reset();for(app,k)in[("apps/left",key(55)),("apps/right",key(56))]{crate::run(authorized::create_dir_all(authorized::Actor::Host,D,app)).unwrap();crate::run(stamp_directory_key_async(D,app,k)).unwrap();crate::access_key_db::grant(1,k);}let owner=0x80000001;let old=opened(owner,"apps/left/target",1|2|16);let same=opened(owner,"apps/left/staged",1|2|16);let _replacement=opened(1,"apps/right/replacement",1|2|16);rename("apps/right/replacement","apps/left/target");let new=opened(owner,"apps/left/target",1);assert_eq!(id(call(owner,15,0,old,same,&[]).unwrap()),1);assert_eq!(id(call(owner,15,0,old,new,&[]).unwrap()),0,"compare the retained object, not its reused path");crate::access_key_db::reuse_slot();assert_eq!(call(owner,15,0,old,same,&[]),Err(-19));
    }
    #[test]fn access_equivalence_rejects_cross_root_objects_and_invalid_wire_fields(){
     reset();let first=opened(1,"file",1|2|16);let second_index=ROOTS.lock()[0].index.clone();ROOTS.lock().push(RootMount{disk_id:block::DeviceHandle(2).id(),seq:1,index:second_index});let second=id(crate::run(open(1,block::DeviceHandle(2),"file",1)).unwrap());assert_eq!(call(1,15,0,first,second,&[]),Err(-20));let mut bytes=Vec::new();bytes.extend_from_slice(&15u32.to_le_bytes());bytes.extend_from_slice(&0u32.to_le_bytes());bytes.extend_from_slice(&first.to_le_bytes());bytes.extend_from_slice(&second.to_le_bytes());assert!(Command::decode(&bytes).is_ok());bytes[4]=1;assert!(Command::decode(&bytes).is_err());bytes[4]=0;bytes.push(0);assert!(Command::decode(&bytes).is_err());
    }
    #[test]fn requests_validate_flags_and_bounds(){let mut request=vec![0;24];request[0..4].copy_from_slice(&2u32.to_le_bytes());request[8..16].copy_from_slice(&1u64.to_le_bytes());request[16..24].copy_from_slice(&u64::MAX.to_le_bytes());assert!(Command::decode(&request).is_err());request[16..24].copy_from_slice(&1u64.to_le_bytes());assert!(Command::decode(&request).is_ok());request.push(0);assert!(Command::decode(&request).is_err());}
   }
  }
 }
}
