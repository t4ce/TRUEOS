#!/usr/bin/env python3
"""Exercise production provisioning/store/policy, with fault-injected host storage.

The real engine's key inheritance and lease authorization have separate tests.
This fixture checks durable publication and grant ordering, not block drivers.
"""
from pathlib import Path
import argparse, json, re, subprocess, tempfile
ROOT = Path(__file__).resolve().parents[2]
HARNESS = r'''
#![allow(dead_code)]
extern crate alloc;
use std::collections::BTreeMap;
use std::sync::{Mutex, atomic::{AtomicBool, AtomicUsize, Ordering}};
use trueos_crypto::AccountId;
use trueos_fs::RecordKey;
#[path="@ROOT@/src/access_key_db.rs"] mod access_key_db;
#[path="@ROOT@/src/allports.rs"] mod allports;
#[path="@ROOT@/src/access_key_store.rs"] mod access_key_store;
#[path="@ROOT@/src/access_key_workspace.rs"] mod access_key_workspace;
macro_rules! log_warn { (target:$t:expr;$($a:tt)*) => {{ let _=format_args!($($a)*); }}; }
pub(crate) use log_warn;
mod allcaps { pub mod hv { pub const VM_ID_LIMIT:usize=4; } }
mod allocators { pub fn with_host_alloc_domain_strong<T>(f:impl FnOnce()->T)->T { f() } }
mod hv {
 pub mod blueprint { pub fn app_fs_root_for_archive(a:&str,_:&[u8])->String { format!("apps/{}",a.strip_suffix(".bp").unwrap_or(a)) } pub fn uses_private_persistent_files(a:&str)->bool{matches!(a,"xerj.bp"|"xerj-service.bp")} }
 pub fn vm_run_generation(_:u8)->Option<u64> { None }
 pub fn with_blueprint_network_identity<T>(_:u8,_:u64,_:impl FnOnce(&str,bool)->T)->Option<T> { None }
}
mod wait {
 pub struct EmbassySpinRawMutex(spin::Mutex<()>);
 unsafe impl embassy_sync::blocking_mutex::raw::RawMutex for EmbassySpinRawMutex {
  const INIT:Self=Self(spin::Mutex::new(()));
  fn lock<R>(&self,f:impl FnOnce()->R)->R {let _g=self.0.lock();f()}
 }
}
mod disc { pub mod block {
 #[derive(Clone,Copy)]pub struct DeviceHandle;
 #[derive(Clone,Copy,Debug,PartialEq)]pub enum Error{Io,Corrupted,NotReady}
} }
mod tyche {
 pub fn fill_bytes(bytes:&mut[u8])->bool {
  if crate::FAIL_ENTROPY.swap(false,crate::Ordering::SeqCst){return false;}
  let n=crate::ENTROPY.fetch_add(1,crate::Ordering::SeqCst) as u8;
  bytes.fill(n.max(1)); true
 }
}
mod r {
 pub mod io {pub mod kfs {
  #[derive(Clone,Copy,Debug,PartialEq)]pub enum FsError{NoRoot,NotFound,BadPath,NoSpace,AlreadyExists,PermissionDenied,Device(crate::disc::block::Error)}
  pub type Result<T>=core::result::Result<T,FsError>;
  impl From<crate::disc::block::Error> for FsError{fn from(e:crate::disc::block::Error)->Self{Self::Device(e)}}
 }}
 pub mod fs {
  pub mod trueosfs {
   pub mod authorized { #[derive(Clone, Copy, Debug, Eq, PartialEq)]pub enum Actor{Host,Public,Vm(u8,u64)} }
   use crate::*;pub use trueos_fs::{RecordKey,ContentTypeId};use crate::disc::block::{DeviceHandle,Error};use sha2::{Digest,Sha256};
   #[derive(Clone,Copy)]pub struct NodeInfo{pub record_key:RecordKey,pub kind:trueos_fs::NodeKind}
   pub enum CheckedWriteError{Device(Error),AlreadyExists,Conflict}
   pub fn primary_root_handle()->Option<DeviceHandle>{Some(DeviceHandle)}
   pub async fn node_info_async(_:DeviceHandle,path:&str)->Result<Option<NodeInfo>,Error>{Ok(KEYS.lock().unwrap().get(path).copied().map(|record_key|NodeInfo{record_key,kind:trueos_fs::NodeKind::Directory}))}
   pub async fn file_out_async(_:DeviceHandle,path:&str)->Result<Option<Vec<u8>>,Error>{EVENTS.lock().unwrap().push("read");if FAIL_READ.swap(false,Ordering::SeqCst){return Err(Error::Io)}Ok(FILES.lock().unwrap().get(path).cloned())}
   pub async fn dir_create_all_async(_:DeviceHandle,_:&str)->Result<bool,Error>{EVENTS.lock().unwrap().push("mkdir");Ok(true)}
   pub async fn file_in_typed_checked_async(_:DeviceHandle,path:&str,bytes:&[u8],_:ContentTypeId,create_new:bool,expected:Option<[u8;32]>,_:bool)->Result<bool,CheckedWriteError>{
    EVENTS.lock().unwrap().push("publish");if FAIL_PUBLISH.swap(false,Ordering::SeqCst)||path.ends_with("/.trueos-private-root")&&FAIL_MARKER.swap(false,Ordering::SeqCst){return Err(CheckedWriteError::Device(Error::Io))}
    let mut fs=FILES.lock().unwrap();let old=fs.get(path);
    if create_new&&old.is_some(){return Err(CheckedWriteError::AlreadyExists)}
    if let Some(expected)=expected{if old.map(|b|<[u8;32]>::from(Sha256::digest(b)))!=Some(expected){return Err(CheckedWriteError::Conflict)}}
    fs.insert(path.into(),bytes.to_vec());Ok(true)
   }
   pub async fn stamp_directory_key_async(_:DeviceHandle,path:&str,key:RecordKey)->Result<bool,Error>{EVENTS.lock().unwrap().push("stamp");if FAIL_STAMP.swap(false,Ordering::SeqCst){return Ok(false)}let mut keys=KEYS.lock().unwrap();if keys.get(path).is_some_and(|k|*k!=RecordKey::Ffa&&*k!=key){return Ok(false)}keys.insert(path.into(),key);Ok(true)}
   pub async fn stamp_directory_record_key_async(disk:DeviceHandle,path:&str,key:RecordKey)->Result<bool,Error>{stamp_directory_key_async(disk,path,key).await}
   pub async fn dir_rename_async(_:DeviceHandle,old:&str,new:&str)->Result<bool,Error>{
    let mut keys=KEYS.lock().unwrap();if keys.contains_key(new){return Ok(false)}
    let Some(key)=keys.remove(old)else{return Ok(false)};keys.insert(new.into(),key);
    let mut files=FILES.lock().unwrap();let moved:Vec<_>=files.iter().filter(|(p,_)|p.starts_with(&format!("{old}/"))).map(|(p,b)|(p.clone(),b.clone())).collect();
    for(p,b)in moved{files.remove(&p);files.insert(format!("{new}{}",&p[old.len()..]),b);}
    EVENTS.lock().unwrap().push("rename");Ok(true)
   }
  }
  pub mod volatile_files {
   #[derive(Debug,Default)]pub struct SeedStats;
   pub async fn prepare(_:&str)->crate::r::io::kfs::Result<SeedStats>{crate::EVENTS.lock().unwrap().push("seed");if crate::FAIL_SEED.swap(false,crate::Ordering::SeqCst){Err(crate::r::io::kfs::FsError::NoSpace)}else{Ok(SeedStats)}}
   pub async fn stamp_workspace_key(_:&str,_:trueos_fs::RecordKey)->crate::r::io::kfs::Result<()>{crate::EVENTS.lock().unwrap().push("ram-stamp");Ok(())}
  }
 }
}
static FILES:Mutex<BTreeMap<String,Vec<u8>>>=Mutex::new(BTreeMap::new());
static KEYS:Mutex<BTreeMap<String,RecordKey>>=Mutex::new(BTreeMap::new());
static EVENTS:Mutex<Vec<&'static str>>=Mutex::new(Vec::new());
static ENTROPY:AtomicUsize=AtomicUsize::new(1);
static FAIL_ENTROPY:AtomicBool=AtomicBool::new(false);
static FAIL_READ:AtomicBool=AtomicBool::new(false);
static FAIL_PUBLISH:AtomicBool=AtomicBool::new(false);
static FAIL_MARKER:AtomicBool=AtomicBool::new(false);
static FAIL_STAMP:AtomicBool=AtomicBool::new(false);
static FAIL_SEED:AtomicBool=AtomicBool::new(false);
fn run<F:std::future::Future>(f:F)->F::Output{let mut f=std::pin::pin!(f);let mut cx=std::task::Context::from_waker(std::task::Waker::noop());loop{if let std::task::Poll::Ready(x)=f.as_mut().poll(&mut cx){return x}}}
fn reset(){FILES.lock().unwrap().clear();KEYS.lock().unwrap().clear();EVENTS.lock().unwrap().clear();for flag in [&FAIL_ENTROPY,&FAIL_READ,&FAIL_PUBLISH,&FAIL_MARKER,&FAIL_STAMP,&FAIL_SEED]{flag.store(false,Ordering::SeqCst)}access_key_db::configure_policy(|db|*db=trueos_fs::access::AccessKeyDb::new());for vm in 0..4{access_key_db::clear_vm(vm)}}
const ALICE:AccountId=AccountId::new(1);const BOB:AccountId=AccountId::new(2);
fn prepare(root:&str,account:Option<AccountId>)->r::io::kfs::Result<r::fs::volatile_files::SeedStats>{run(access_key_workspace::prepare("codex.bp",root,account))}
fn bound_key(root:&str)->RecordKey{KEYS.lock().unwrap()[root]}
#[test]fn anonymous_or_noncanonical_launch_cannot_touch_storage(){reset();assert!(prepare("apps/codex_anon",None).is_err());assert!(prepare("apps/other",Some(ALICE)).is_err());assert!(EVENTS.lock().unwrap().is_empty());}
#[test]fn durable_key_reused_after_policy_reset_and_second_instance(){reset();let root="apps/codex_reuse";prepare(root,Some(ALICE)).unwrap();let key=bound_key(root);let image=FILES.lock().unwrap()[access_key_workspace::CONFIGURATION_DB_PATH].clone();assert_eq!(*EVENTS.lock().unwrap(),vec!["read","mkdir","publish","read","mkdir","stamp","seed","ram-stamp"]);access_key_db::configure_policy(|db|*db=trueos_fs::access::AccessKeyDb::new());prepare(root,Some(ALICE)).unwrap();assert_eq!(bound_key(root),key);assert_eq!(FILES.lock().unwrap()[access_key_workspace::CONFIGURATION_DB_PATH],image);for vm in [0,1]{access_key_db::bind_launch(vm,"codex.bp",root,Some(ALICE));assert_eq!(access_key_db::authorize_protected_workspace(vm,key),Ok(()));}}
#[test]fn foreign_owner_cannot_reassign_or_start_existing_tree(){reset();let root="apps/codex_foreign";prepare(root,Some(ALICE)).unwrap();let before=FILES.lock().unwrap().clone();EVENTS.lock().unwrap().clear();assert_eq!(prepare(root,Some(BOB)).unwrap_err(),r::io::kfs::FsError::PermissionDenied);assert_eq!(*EVENTS.lock().unwrap(),vec!["read"]);assert_eq!(*FILES.lock().unwrap(),before);access_key_db::bind_launch(0,"codex.bp",root,Some(BOB));assert!(access_key_db::authorize_protected_workspace(0,bound_key(root)).is_err());}
#[test]fn publication_failure_never_stamps_or_grants(){reset();FAIL_PUBLISH.store(true,Ordering::SeqCst);let root="apps/codex_pubfail";assert!(prepare(root,Some(ALICE)).is_err());assert!(KEYS.lock().unwrap().is_empty());assert!(FILES.lock().unwrap().is_empty());assert!(!EVENTS.lock().unwrap().contains(&"seed"));}
#[test]fn failed_stamp_or_ram_preparation_never_grants_and_can_retry(){reset();let root="apps/codex_stampfail";FAIL_STAMP.store(true,Ordering::SeqCst);assert!(prepare(root,Some(ALICE)).is_err());let image=FILES.lock().unwrap()[access_key_workspace::CONFIGURATION_DB_PATH].clone();FAIL_SEED.store(true,Ordering::SeqCst);assert!(prepare(root,Some(ALICE)).is_err());let key=bound_key(root);access_key_db::bind_launch(0,"codex.bp",root,Some(ALICE));assert!(access_key_db::authorize_protected_workspace(0,key).is_err());prepare(root,Some(ALICE)).unwrap();assert_eq!(FILES.lock().unwrap()[access_key_workspace::CONFIGURATION_DB_PATH],image);assert_eq!(access_key_db::authorize_protected_workspace(0,key),Ok(()));}
#[test]fn read_or_entropy_failure_cannot_initialize_a_new_catalog(){reset();FAIL_READ.store(true,Ordering::SeqCst);assert!(prepare("apps/codex_readfail",Some(ALICE)).is_err());FAIL_ENTROPY.store(true,Ordering::SeqCst);assert!(prepare("apps/codex_rngfail",Some(ALICE)).is_err());assert!(FILES.lock().unwrap().is_empty());assert!(KEYS.lock().unwrap().is_empty());}
#[test]fn persistent_apps_publish_private_marker_without_ram_overlay(){
 reset();let root="apps/xerj_persistent";
 assert!(!access_key_db::owned_workspace_prepared("xerj.bp",root,Some(ALICE)));
 run(access_key_workspace::prepare_persistent("xerj.bp",root,Some(ALICE))).unwrap();
 assert_ne!(bound_key(root),RecordKey::Ffa);
 assert_eq!(FILES.lock().unwrap()[&format!("{root}/.trueos-private-root")],b"trueos-private-workspace-v1\n");
 assert_eq!(*EVENTS.lock().unwrap(),vec!["read","mkdir","publish","read","mkdir","stamp","publish"]);
 assert!(access_key_db::owned_workspace_prepared("xerj.bp",root,Some(ALICE)));
 assert!(!access_key_db::owned_workspace_prepared("xerj.bp",root,None));
 assert!(!access_key_db::owned_workspace_prepared("xerj.bp",root,Some(BOB)));
 access_key_db::bind_launch(0,"xerj.bp",root,Some(ALICE));
 assert_eq!(access_key_db::authorize_protected_workspace(0,bound_key(root)),Ok(()));
}
#[test]fn persistent_marker_failure_never_grants_and_retry_reuses_key(){
 reset();let root="apps/xerj_marker_failure";FAIL_MARKER.store(true,Ordering::SeqCst);
 assert!(run(access_key_workspace::prepare_persistent("xerj.bp",root,Some(ALICE))).is_err());
 let key=bound_key(root);let image=FILES.lock().unwrap()[access_key_workspace::CONFIGURATION_DB_PATH].clone();
 assert!(!access_key_db::owned_workspace_prepared("xerj.bp",root,Some(ALICE)));
 access_key_db::bind_launch(0,"xerj.bp",root,Some(ALICE));assert!(access_key_db::authorize_protected_workspace(0,key).is_err());
 run(access_key_workspace::prepare_persistent("xerj.bp",root,Some(ALICE))).unwrap();
 assert_eq!(bound_key(root),key);assert_eq!(FILES.lock().unwrap()[access_key_workspace::CONFIGURATION_DB_PATH],image);
 assert_eq!(access_key_db::authorize_protected_workspace(0,key),Ok(()));
 assert!(!EVENTS.lock().unwrap().contains(&"seed"));
}
#[test]fn persistent_owner_and_app_checks_precede_any_secret_write(){
 reset();assert!(run(access_key_workspace::prepare_persistent("other.bp","apps/other",Some(ALICE))).is_err());
 assert!(run(access_key_workspace::prepare_persistent("xerj.bp","apps/xerj_anon",None)).is_err());assert!(EVENTS.lock().unwrap().is_empty());
 let root="apps/xerj-service_persistent_owner";
 run(access_key_workspace::prepare_persistent("xerj-service.bp",root,Some(ALICE))).unwrap();
 let before=FILES.lock().unwrap().clone();EVENTS.lock().unwrap().clear();
 assert_eq!(run(access_key_workspace::prepare_persistent("xerj-service.bp",root,Some(BOB))).unwrap_err(),r::io::kfs::FsError::PermissionDenied);
 assert_eq!(*FILES.lock().unwrap(),before);assert_eq!(*EVENTS.lock().unwrap(),vec!["read"]);
}
#[test]fn sqlite_adopts_existing_images_without_copy_and_rejects_conflicts_or_foreign_owner(){
 reset();const OLD:&str="apps/common/sqlite-service/codex";const NEW:&str="apps/codex/.codex/sqlite-service/codex";
 KEYS.lock().unwrap().insert(OLD.into(),RecordKey::Ffa);FILES.lock().unwrap().insert(format!("{OLD}/db-0123456789abcdef.sqlite"),b"existing sqlite image bytes".to_vec());
 run(access_key_workspace::prepare_sqlite("sqlite.bp","apps/sqlite",Some(ALICE))).unwrap();
 assert!(!KEYS.lock().unwrap().contains_key(OLD));assert_eq!(bound_key(NEW),bound_key("apps/codex"));
 assert_eq!(FILES.lock().unwrap()[&format!("{NEW}/db-0123456789abcdef.sqlite")],b"existing sqlite image bytes");
 assert!(!FILES.lock().unwrap().contains_key(&format!("{OLD}/db-0123456789abcdef.sqlite")));
 let events=EVENTS.lock().unwrap().clone();assert!(events.iter().rposition(|e|*e=="stamp").unwrap()<events.iter().position(|e|*e=="rename").unwrap());
 access_key_db::bind_launch(0,"sqlite.bp","apps/sqlite",Some(ALICE));access_key_db::bind_codex_sqlite(0).unwrap();assert_eq!(access_key_db::authorize_protected_workspace(0,bound_key(NEW)),Ok(()));
 // Revoking an explicit administrative copy must preserve this native dependency grant.
 for enabled in [true,false]{run(access_key_workspace::save_admin_change(&access_key_store::AdminChange::Grant{account:ALICE,app:"sqlite".into(),key:bound_key(NEW),enabled})).unwrap();}
 assert_eq!(access_key_db::authorize_record(0,bound_key(NEW)),Ok(()));
 assert_eq!(access_key_db::authorize_protected_workspace(0,bound_key(NEW)),Ok(()));
 let before=FILES.lock().unwrap().clone();KEYS.lock().unwrap().insert(OLD.into(),RecordKey::Ffa);
 assert_eq!(run(access_key_workspace::prepare_sqlite("sqlite.bp","apps/sqlite",Some(ALICE))).unwrap_err(),r::io::kfs::FsError::AlreadyExists);assert_eq!(*FILES.lock().unwrap(),before);
 assert_eq!(run(access_key_workspace::prepare_sqlite("sqlite.bp","apps/sqlite",Some(BOB))).unwrap_err(),r::io::kfs::FsError::PermissionDenied);assert_eq!(*FILES.lock().unwrap(),before);
 assert!(run(access_key_workspace::prepare_sqlite("other.bp","apps/other",Some(ALICE))).is_err());
}

#[path="@ROOT@/src/shell3/system/keys_model.rs"] mod keys_model;
#[test]fn keys_command_resolves_rows_aliases_and_explicit_users(){
 use keys_model::command;use access_key_store::AdminChange;
 let keys=[RecordKey::Ffa,access_key_store::software_key([9;32]).unwrap()];
 let aliases=vec![(keys[1],String::from("codex"))];
 match command("grant codex termdir",&keys,&aliases,Some(ALICE)).unwrap().unwrap(){
  AdminChange::Grant{account,app,key,enabled}=>{assert_eq!(account,ALICE);assert_eq!(app,"termdir");assert_eq!(key,keys[1]);assert!(enabled)},_=>panic!()
 }
 assert!(matches!(command("revoke 1 termdir 2",&keys,&aliases,None).unwrap(),Some(AdminChange::Grant{account:BOB,enabled:false,..})));
 for text in ["grant 9 termdir", "grant 1 ../termdir", "grant 1 termdir 2 extra", "alias 1 123", "grant 1 apps/termdir"]{assert!(command(text,&keys,&aliases,Some(ALICE)).is_err(),"{text}");}
 assert!(command("grant 1 termdir",&keys,&aliases,None).is_err());
 assert!(command("refresh",&keys,&aliases,None).unwrap().is_none());
}
#[test]fn keys_input_handles_split_reports_text_crlf_utf8_backspace_and_escape(){
 use keys_model::{Input,Event};let mut input=Input::default();
 assert!(input.feed(b"alias 1 caf",0).is_empty());assert!(input.feed("é".as_bytes(),0).is_empty());
 input.feed(&[127],0);assert_eq!(input.text(),"alias 1 caf");
 assert!(input.feed(b"\x1b[",1).is_empty());assert_eq!(input.feed(b"B",2),vec![Event::Scroll(1)]);
 assert!(input.feed(b"\x1b[<0;1;2M",2).is_empty());assert_eq!(input.text(),"alias 1 caf");
 assert_eq!(input.feed(b"\r\n",3),vec![Event::Submit(String::from("alias 1 caf"))]);
 input.feed(b"\x1b",4);assert_eq!(input.timeout(80_000_000),Some(Event::Quit));
}
#[test]fn keys_termdir_grant_is_durable_immediate_and_revocable(){
 use access_key_store::{AdminChange,Catalog};reset();
 prepare("apps/codex_keys_admin",Some(ALICE)).unwrap();let key=bound_key("apps/codex_keys_admin");
 access_key_db::bind_launch(1,"termdir.bp","apps/termdir",Some(ALICE));
 assert!(access_key_db::authorize_record(1,key).is_err());
 let alias=AdminChange::Alias{key,name:"codex-workspace".into()};
 run(access_key_workspace::save_admin_change(&alias)).unwrap();
 let grant=AdminChange::Grant{account:ALICE,app:"termdir".into(),key,enabled:true};
 run(access_key_workspace::save_admin_change(&grant)).unwrap();
 assert_eq!(access_key_db::authorize_record(1,key),Ok(()));
 let Catalog{workspaces,aliases,grants}=run(access_key_workspace::load_admin_catalog()).unwrap();
 assert_eq!(workspaces.len(),1);assert_eq!(aliases,vec![(key,String::from("codex-workspace"))]);assert_eq!(grants,vec![(ALICE,String::from("termdir"),key)]);
 access_key_db::configure_policy(|db|*db=trueos_fs::access::AccessKeyDb::new());
 assert!(access_key_db::authorize_record(1,key).is_err());
 run(access_key_workspace::load_admin_catalog()).unwrap();assert_eq!(access_key_db::authorize_record(1,key),Ok(()));
 access_key_db::bind_launch(2,"termdir.bp","apps/termdir",Some(BOB));assert!(access_key_db::authorize_record(2,key).is_err());
 access_key_db::bind_launch(3,"termdir.bp","apps/termdir_other",Some(ALICE));assert!(access_key_db::authorize_record(3,key).is_err());
 let revoke=AdminChange::Grant{account:ALICE,app:"termdir".into(),key,enabled:false};
 run(access_key_workspace::save_admin_change(&revoke)).unwrap();assert!(access_key_db::authorize_record(1,key).is_err());
}
#[test]fn keys_failed_publication_never_installs_grants_or_overwrites_other_tables(){
 use access_key_store::AdminChange;reset();prepare("apps/codex_keys_fail",Some(ALICE)).unwrap();let key=bound_key("apps/codex_keys_fail");
 access_key_db::bind_launch(1,"termdir.bp","apps/termdir",Some(ALICE));let before=FILES.lock().unwrap().clone();
 FAIL_PUBLISH.store(true,Ordering::SeqCst);
 assert!(run(access_key_workspace::save_admin_change(&AdminChange::Grant{account:ALICE,app:"termdir".into(),key,enabled:true})).is_err());
 assert!(access_key_db::authorize_record(1,key).is_err());assert_eq!(*FILES.lock().unwrap(),before);
}
'''
def main():
 p=argparse.ArgumentParser();p.add_argument('--target-dir',type=Path);p.add_argument('--release',action='store_true');a=p.parse_args()
 channel=re.search(r'channel\s*=\s*"([^"]+)"',(ROOT/'rust-toolchain.toml').read_text())[1]
 with tempfile.TemporaryDirectory(prefix='trueos-owned-workspace-') as temporary:
  d=Path(temporary);(d/'lib.rs').write_text(HARNESS.replace('@ROOT@',str(ROOT)))
  (d/'Cargo.toml').write_text('[package]\nname="trueos-owned-workspace-tests"\nversion="0.0.0"\nedition="2024"\n[lib]\npath="lib.rs"\n[workspace]\n[dependencies]\n'+''.join(f'{name}={{path={json.dumps(str(path))}, features=["std"]}}\n' if name=='trueos-redb' else f'{name}={{path={json.dumps(str(path))}}}\n' for name,path in [('trueos-fs',ROOT/'crates/trueos-fs'),('trueos-crypto',ROOT/'crates/trueos-crypto'),('trueos-redb',ROOT.parent/'TRUEOS-Blueprints/crates/trueos-redb')])+'spin="0.10"\nsha2="0.10.9"\nembassy-sync="0.8"\n')
  cmd=['cargo','+'+channel,'test','--offline','--target','x86_64-unknown-linux-gnu']
  if a.release:cmd+=['--release']
  if a.target_dir:cmd+=['--target-dir',str(a.target_dir)]
  subprocess.run(cmd+['--','--test-threads=1'],cwd=d,check=True)
if __name__=='__main__':main()
