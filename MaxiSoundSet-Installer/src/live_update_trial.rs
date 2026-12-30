//! Explicitly consented project-local authentic helper trial. Prepare is read-only
//! outside the workspace; normal app/helper launch and real registration are opt-in.
use crate::{operations,platform,running_app,update_handoff as shared};
use anyhow::{ensure,Context,Result};
use serde::{Deserialize,Serialize};
use sha2::{Digest,Sha256};
use std::{collections::BTreeMap,fs,path::{Path,PathBuf},process::{Child,Command,Stdio},time::{Duration,Instant}};
use std::os::windows::{io::{AsRawHandle,FromRawHandle,OwnedHandle},process::CommandExt};
use windows::{core::{Interface,PCWSTR,PWSTR},Win32::{Foundation::{CloseHandle,GetLastError,HANDLE,ERROR_ALREADY_EXISTS,ERROR_INVALID_PARAMETER,WAIT_OBJECT_0,WAIT_TIMEOUT},
    Media::Audio::{eRender,Endpoints::IAudioEndpointVolume,IMMDeviceEnumerator,MMDeviceEnumerator,DEVICE_STATE_ACTIVE},
    System::{Com::{CoCreateInstance,CoTaskMemFree,CLSCTX_ALL},Diagnostics::ToolHelp::*,Threading::*}}};

const APP_SHA:&str="9e4f8acfe9e0aafd08d30335b62b31176a69c6fe4c9efc103a0f8ecbff483401";
const OLD_SHA:&str="c71f3d2573ad848dca778e38479293e39b15f5e294401ef255dfb8609b8da5e5";
const OLD_SETUP_SHA:&str="b3b569033751dd7aa6363defbaee7e2ca2fa608216357271274a1f54f0f8dd30";
const SETUP_SHA:&str="b7355f0c9b0982d5f432da466c351e31afaf580637c7e7b0017878ee6cdae4f7";
const SENTINEL:&[u8]=b"Unknown trial data: preserve these exact bytes\0\xff\r\n";

#[derive(Serialize,Deserialize)] #[serde(deny_unknown_fields)]
struct Plan {schema:u32,nonce:String,run:PathBuf,root:PathBuf,temp:PathBuf,helper:PathBuf,controller:PathBuf,controller_sha256:String,
    original_dev:PathBuf,original_registered_root:PathBuf,physical:String,registry:serde_json::Value,initial_files:BTreeMap<String,String>,sources:BTreeMap<PathBuf,String>}
#[derive(Clone,Serialize,Deserialize)] #[serde(deny_unknown_fields)]
struct Audio {roles:Vec<String>,endpoints:BTreeMap<String,(u32,bool)>}
#[derive(Serialize,Deserialize)] #[serde(deny_unknown_fields)]
struct Journal {nonce:String,plan_sha256:String,registry:serde_json::Value,audio:Audio}
#[derive(Serialize,Deserialize)] #[serde(deny_unknown_fields)]
struct Activation {nonce:String,old_pid:u32,active:bool,windows_mode:bool,target:i32,cua_evidence:String}

fn sha(bytes:&[u8])->String {format!("{:x}",Sha256::digest(bytes))}
fn hash(path:&Path)->Result<String> {Ok(sha(&fs::read(path)?))}
fn verify(bytes:&[u8],expected:&str)->Result<()> {ensure!(sha(bytes).eq_ignore_ascii_case(expected),"Trusted SHA-256 differs");Ok(())}
fn workspace()->Result<PathBuf> {shared::canonical(Path::new(env!("CARGO_MANIFEST_DIR")).parent().and_then(Path::parent).context("Missing workspace")?)}
fn owned(path:&Path)->Result<PathBuf> {let path=shared::canonical(path)?;ensure!(path.starts_with(workspace()?) && path!=workspace()?,"Trial path must remain strictly inside this workspace");Ok(path)}
fn publish<T:Serialize>(path:&Path,value:&T)->Result<()> {shared::write_json(path,value)}
fn event(run:&Path,name:&str,value:serde_json::Value)->Result<()> {publish(&run.join(format!("{name}.json")),&value)}
fn files(root:&Path,path:&Path)->Result<BTreeMap<String,String>> {
    shared::no_links(path)?;let mut result=BTreeMap::new();
    for entry in fs::read_dir(path)? {let entry=entry?;let path=entry.path();shared::no_links(&path)?;
        if entry.file_type()?.is_dir(){result.extend(files(root,&path)?);}else{ensure!(entry.file_type()?.is_file(),"Unexpected trial member");result.insert(path.strip_prefix(root)?.to_string_lossy().into_owned(),hash(&path)?);}}
    Ok(result)
}
fn instance_absent()->Result<()> {
    let name=platform::wide("Local\\MaxiSoundSet.Rust.v2");
    let handle=unsafe{CreateMutexW(None,false,PCWSTR(name.as_ptr()))?};let existing=unsafe{GetLastError()}==ERROR_ALREADY_EXISTS;
    unsafe{CloseHandle(handle)?;} ensure!(!existing,"Another MaxiSoundSet v2 instance is still present; close it through its normal UI");Ok(())
}
struct Watch(OwnedHandle);
impl Watch {fn ended(&self)->Result<bool>{let status=unsafe{WaitForSingleObject(HANDLE(self.0.as_raw_handle()),0)};ensure!(status==WAIT_OBJECT_0||status==WAIT_TIMEOUT,"Cannot verify process completion");Ok(status==WAIT_OBJECT_0)}}
fn observe(pid:u32,image:&Path)->Result<Option<Watch>> {
    let handle=match unsafe{OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION|PROCESS_SYNCHRONIZE,false,pid)} {Ok(value)=>value,Err(error) if error.code()==ERROR_INVALID_PARAMETER.to_hresult()=>return Ok(None),Err(error)=>return Err(error.into())};
    let owned=unsafe{OwnedHandle::from_raw_handle(handle.0)};if unsafe{WaitForSingleObject(handle,0)}==WAIT_OBJECT_0{return Ok(None);}let mut bytes=vec![0u16;32768];let mut len=bytes.len() as u32;
    unsafe{QueryFullProcessImageNameW(handle,PROCESS_NAME_WIN32,PWSTR(bytes.as_mut_ptr()),&mut len)?;}
    let actual=PathBuf::from(String::from_utf16(&bytes[..len as usize])?);
    if !shared::same(&actual,image){return Ok(None);}Ok(Some(Watch(owned)))
}
fn helper_quiet(image:&Path)->Result<()> {
    let raw=unsafe{CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS,0)?};let _snapshot=unsafe{OwnedHandle::from_raw_handle(raw.0)};
    let mut entry=PROCESSENTRY32W{dwSize:std::mem::size_of::<PROCESSENTRY32W>() as u32,..Default::default()};
    let mut next=unsafe{Process32FirstW(raw,&mut entry)};
    loop {match next {Ok(())=>(),Err(error) if error.code()==windows::Win32::Foundation::ERROR_NO_MORE_FILES.to_hresult()=>break,Err(error)=>return Err(error.into())}
        let length=entry.szExeFile.iter().position(|value|*value==0).unwrap_or(entry.szExeFile.len());
        if String::from_utf16_lossy(&entry.szExeFile[..length]).eq_ignore_ascii_case("Setup.exe") {
            if let Some(watch)=observe(entry.th32ProcessID,image)?{ensure!(watch.ended()?,"Owned production helper is still running; restore-only must wait");}}
        next=unsafe{Process32NextW(raw,&mut entry)};
    }Ok(())
}
fn raw_string(value:&str)->serde_json::Value {serde_json::json!({"kind":1,"bytes":value.encode_utf16().chain(Some(0)).flat_map(u16::to_le_bytes).collect::<Vec<_>>()})}
fn registered_location(record:&serde_json::Value)->Result<PathBuf> {
    let raw=&record["values"][2]["value"];ensure!(raw["kind"]==1,"Baseline InstallLocation must be REG_SZ");
    let bytes:Vec<u8>=serde_json::from_value(raw["bytes"].clone())?;ensure!(bytes.len()>=2&&bytes.len()%2==0,"Invalid baseline InstallLocation bytes");
    let mut text:Vec<u16>=bytes.chunks_exact(2).map(|pair|u16::from_le_bytes([pair[0],pair[1]])).collect();
    ensure!(text.pop()==Some(0)&&!text.contains(&0),"Invalid baseline InstallLocation termination");Ok(PathBuf::from(String::from_utf16(&text)?))
}
fn expected_registration(plan:&Plan,version:&str)->Result<serde_json::Value> {
    let mut record=plan.registry.clone();let app=plan.root.join("MaxiSoundSet.exe");
    let texts:[(&str,String);6]=[("DisplayName","MAXI SOUNDSET".into()),("DisplayVersion",version.into()),("InstallLocation",plan.root.display().to_string()),("UninstallString",format!("\"{}\"",plan.root.join("Uninstall.exe").display())),("DisplayIcon",format!("{},0",app.display())),("Publisher","MAXI SOUNDSET".into())];
    let size=if version=="1.0.3" {(23_885_824u64+43_865_600)/1024}else{(21_486_080u64+39_537_664)/1024};
    for entry in record["values"].as_array_mut().context("Missing registry values")?.iter_mut().take(9) {let name=entry["name"].as_str().context("Missing registry name")?;
        entry["value"]=if let Some((_,text))=texts.iter().find(|(key,_)|*key==name){raw_string(text)}else{let number=if name=="EstimatedSize"{size as u32}else{1};serde_json::json!({"kind":4,"bytes":number.to_le_bytes()})};}
    Ok(record)
}
fn restore_ownership(plan:&Plan,current:&serde_json::Value)->Result<()> {
    platform::Snapshot::trial_from_record(current)?;
    let old=expected_registration(plan,"1.0.3")?;let new=expected_registration(plan,"1.0.4")?;
    let restarted=raw_string(&format!("\"{}\" --startup",plan.original_dev.display()));
    for index in 0..10 {let value=&current["values"][index]["value"];
        let known=value==&plan.registry["values"][index]["value"]||value==&old["values"][index]["value"]||value==&new["values"][index]["value"]
            ||(index==9&&(value.is_null()||value==&restarted));
        ensure!(known,"Selected value diverged from the trusted baseline/trial write-set; stale recovery must not overwrite it");}
    Ok(())
}
fn audio()->Result<Audio> {
    let _com=platform::Com::new()?;let enumerator:IMMDeviceEnumerator=unsafe{CoCreateInstance(&MMDeviceEnumerator,None,CLSCTX_ALL)?};
    let devices=unsafe{enumerator.EnumAudioEndpoints(eRender,DEVICE_STATE_ACTIVE)?};let count=unsafe{devices.GetCount()?};ensure!(count<=128,"Unexpected endpoint count");
    let mut endpoints=BTreeMap::new();
    for index in 0..count {let device=unsafe{devices.Item(index)?};let id=unsafe{device.GetId()?};let text=unsafe{id.to_string()};unsafe{CoTaskMemFree(Some(id.0.cast()));}
        let volume:IAudioEndpointVolume=unsafe{device.Activate(CLSCTX_ALL,None)?};endpoints.insert(text?,(unsafe{volume.GetMasterVolumeLevelScalar()?}.to_bits(),unsafe{volume.GetMute()?}.as_bool()));}
    Ok(Audio{roles:crate::cable_evidence::native_defaults()?,endpoints})
}
fn audio_matches(before:&Audio,after:&Audio)->Result<()> {
    ensure!(before.roles==after.roles && before.endpoints.keys().eq(after.endpoints.keys()),"Audio roles/endpoint inventory changed");
    for (id,(bits,mute)) in &before.endpoints {let (now,now_mute)=after.endpoints[id];ensure!(*mute==now_mute && (f32::from_bits(*bits)-f32::from_bits(now)).abs()<=0.001,"Audio endpoint scalar/mute was not restored within 0.001");}Ok(())
}
fn physical(id:&str)->Result<()> {let inventory=crate::cable_evidence::native_inventory(true)?;ensure!(!inventory.enumeration_failed && inventory.endpoints.iter().any(|endpoint|endpoint.id==id&&endpoint.active&&endpoint.hardware==crate::cable_evidence::Hardware::Physical&&!crate::cable_evidence::is_vb_cable_interface(&endpoint.interface)),"Explicit output must be an active verified physical endpoint");Ok(())}
fn settings(path:&Path)->Result<serde_json::Value>{shared::read_json(path)}
fn configuration(value:&serde_json::Value,physical:&str)->Result<()> {
    ensure!(value["english"]==true&&value["mode"]==0&&value["target"]==0&&value["default_volume"]==0&&value["startup"]==false&&value["startup_active"]==false&&value["auto_route"]==false&&value["output_id"].as_str()==Some(physical),"Known trial settings changed");
    ensure!(value["hotkeys"].as_array().is_some_and(|keys|keys.len()==14&&keys.iter().all(|key|key["enabled"]==false)),"Trial must retain fourteen disabled hotkeys");Ok(())
}
fn load_plan()->Result<(Plan,String)> {
    let path=owned(Path::new(&std::env::var_os("MAXI_LIVE_TRIAL_PLAN").context("Set MAXI_LIVE_TRIAL_PLAN")?))?;
    let bytes=fs::read(&path)?;let trusted=std::env::var("MAXI_LIVE_TRIAL_PLAN_SHA256").context("Set reviewed plan SHA-256")?;verify(&bytes,&trusted)?;
    let plan:Plan=serde_json::from_slice(&bytes)?;ensure!(plan.schema==1&&shared::valid_token(&plan.nonce),"Invalid plan identity");
    ensure!(owned(&plan.run)?==path.parent().context("Missing run")?&&plan.run.file_name().is_some_and(|name|name==format!("live-{}",plan.nonce).as_str()),"Plan run identity differs");
    for (path,expected) in [(&plan.root,plan.run.join("App")),(&plan.temp,plan.run.join("Temp")),(&plan.helper,plan.temp.join(format!("MAXI-SOUNDSET-Update-{}",plan.nonce)).join("Setup.exe")),(&plan.controller,plan.run.join("Tools/TrialController.exe"))] {ensure!(owned(path)?==owned(&expected)?,"Plan path differs from fixed layout");}
    verify(&fs::read(&plan.controller)?,&plan.controller_sha256)?;
    ensure!(shared::same(&std::env::current_exe()?,&plan.controller),"Execute/recovery must run the pinned reviewed controller");
    platform::Snapshot::trial_from_record(&plan.registry)?;
    ensure!(registered_location(&plan.registry)?==plan.original_registered_root,"Plan original lease root differs from trusted registry baseline");
    operations::safe_root(&plan.original_registered_root)?;
    Ok((plan,sha(&bytes)))
}

#[test]
#[ignore="prepare-only; requires an explicit active physical output ID; no app/helper launch or registry writes"]
fn prepare_trial()->Result<()> {
    let workspace=workspace()?;let physical_id=std::env::var("MAXI_LIVE_PHYSICAL_OUTPUT_ID").context("Set the explicitly selected physical output ID")?;physical(&physical_id)?;
    let original_dev=owned(Path::new(&std::env::var_os("MAXI_LIVE_ORIGINAL_APP_PATH").context("Set the actual original dev executable path")?))?;verify(&fs::read(&original_dev)?,APP_SHA)?;
    let registry=platform::Snapshot::capture()?.trial_record();platform::Snapshot::trial_from_record(&registry)?;
    let original_registered_root=registered_location(&registry)?;operations::safe_root(&original_registered_root)?;ensure!(shared::canonical(&original_registered_root)?.is_dir(),"Original registered installation must be an existing local directory");
    let parent=workspace.join("build/verification/1.0.4/live-updater/trials");shared::no_links(&parent)?;fs::create_dir_all(&parent)?;owned(&parent)?;
    let nonce=shared::token()?;let run=parent.join(format!("live-{nonce}"));fs::create_dir(&run)?;
    let root=run.join("App");let temp=run.join("Temp");for path in [&root,&temp,&run.join("Tools")] {fs::create_dir(path)?;}fs::create_dir(root.join("Data"))?;
    operations::safe_root(&root)?;let helper_dir=temp.join(format!("MAXI-SOUNDSET-Update-{nonce}"));fs::create_dir(&helper_dir)?;
    let old=workspace.join("releases/v1.0.3/MAXI-SOUNDSET-v1.0.3.exe");let old_setup=workspace.join("releases/v1.0.3/MAXI-SOUNDSET-v1.0.3-Setup.exe");
    let production=workspace.join("build/verification/1.0.4/live-updater/Setup.exe");let candidate=workspace.join("build/candidates/1.0.4-dev-tray-keyboard-safety/MAXI-SOUNDSET-v1.0.4-dev.exe");
    let mut sources=BTreeMap::new();for (path,expected,version) in [(&old,OLD_SHA,"1.0.3"),(&old_setup,OLD_SETUP_SHA,"1.0.3"),(&production,SETUP_SHA,"1.0.4"),(&candidate,APP_SHA,"1.0.4")] {let bytes=fs::read(owned(path)?)?;verify(&bytes,expected)?;ensure!(shared::payload_version(&bytes)?==version,"Source PE version differs");sources.insert(path.clone(),expected.into());}
    let setup_bytes=fs::read(&production)?;verify(operations::APP,APP_SHA)?;
    let pe=u32::from_le_bytes(setup_bytes.get(0x3c..0x40).context("Missing PE offset")?.try_into()?) as usize;
    ensure!(u16::from_le_bytes(setup_bytes.get(pe+24+68..pe+24+70).context("Missing PE subsystem")?.try_into()?)==2,"Setup must be a production GUI executable, not libtest");
    let embedded=setup_bytes.windows(2).enumerate().find(|(index,word)|*word==b"MZ"&&setup_bytes.get(*index..index+operations::APP.len())==Some(operations::APP)).map(|(index,_)|index).context("Production setup does not contain the exact current app payload")?;
    fs::copy(&old,root.join("MaxiSoundSet.exe"))?;fs::copy(&old_setup,root.join("Uninstall.exe"))?;let helper=helper_dir.join("Setup.exe");fs::copy(&production,&helper)?;
    for name in ["EULA_FA.md","EULA_EN.md","THIRD-PARTY-NOTICES.md","ThirdParty-Licenses.txt"] {fs::copy(workspace.join("src/MaxiSoundSet-Installer/assets").join(name),root.join(name))?;}
    fs::copy(workspace.join("src/MaxiSoundSet-Rust/LICENSE.txt"),root.join("LICENSE.txt"))?;
    publish(&root.join(shared::MARKER),&serde_json::json!({"identity":shared::IDENTITY,"root":root,"version":"1.0.3","files":shared::OWNED_FILES,"desktop":false,"startup":false,"integrated":true,"sha256":OLD_SHA}))?;
    let config=serde_json::json!({"english":true,"mode":0,"target":0,"default_volume":0,"startup":false,"startup_active":false,"was_running":false,"auto_route":false,"output_id":physical_id,"hotkeys":(0..14).map(|_|serde_json::json!({"enabled":false,"modifiers":0,"virtual_key":0})).collect::<Vec<_>>(),"unknown_trial_setting":"ordinary app serialization may remove this"});
    publish(&root.join("Data/settings.json"),&config)?;configuration(&config,&physical_id)?;fs::write(root.join("Data/preserve.bin"),SENTINEL)?;
    let controller=run.join("Tools/TrialController.exe");fs::copy(std::env::current_exe()?,&controller)?;
    let plan=Plan{schema:1,nonce:nonce.clone(),run:run.clone(),root:root.clone(),temp,helper,controller:controller.clone(),controller_sha256:hash(&controller)?,original_dev,original_registered_root,physical:physical_id,registry,initial_files:files(&root,&root)?,sources};
    publish(&run.join("plan.json"),&plan)?;let plan_sha=hash(&run.join("plan.json"))?;
    event(&run,"prepared",serde_json::json!({"nonce":nonce,"plan_sha256":plan_sha,"controller_sha256":plan.controller_sha256,"setup_sha256":SETUP_SHA,"embedded_app_sha256":APP_SHA,"embedded_offset":embedded,"processes_launched":false,"real_registry_written":false,"license_sources":"current source asset texts; two archived executables are authentic"}))?;
    publish(&run.join("activation-template.json"),&Activation{nonce:nonce.clone(),old_pid:0,active:true,windows_mode:true,target:0,cua_evidence:"REPLACE with actual root CUA evidence path".into()})?;
    eprintln!("Prepared plan: {}\nTrusted plan SHA256: {}\nPinned controller: {}\nConsent string after explicit user permission: allow-owned-live-trial:{}",run.join("plan.json").display(),plan_sha,controller.display(),nonce);Ok(())
}

struct Trial {plan:Plan,plan_sha:String,baseline:Audio,old:Option<Child>,helper:Option<Child>,new:Option<Watch>,armed:bool,cleanup_attempted:bool}
impl Trial {
    fn cleanup(&mut self)->Result<()> {
        self.cleanup_attempted=true;let mut errors=Vec::new();let mut helper_ended=true;
        if let Some(helper)=self.helper.as_mut() {let deadline=Instant::now()+Duration::from_secs(90);while helper.try_wait()?.is_none()&&Instant::now()<deadline{std::thread::sleep(Duration::from_millis(50));}
            if helper.try_wait()?.is_none(){helper.kill()?;helper.wait()?;errors.push("Owned helper was stopped after timeout; retained backups require review".into());}helper_ended=helper.try_wait()?.is_some();
        } else if self.plan.run.join("helper-started.json").exists() {let value:serde_json::Value=shared::read_json(&self.plan.run.join("helper-started.json"))?;let pid=value["pid"].as_u64().context("Missing helper PID")? as u32;
            if let Some(watch)=observe(pid,&self.plan.helper)? {helper_ended=watch.ended()?;}}
        ensure!(helper_ended,"Live helper still exists; metadata not restored. Retry restore-only after it ends");
        helper_quiet(&self.plan.helper)?; // also covers interruption between spawn and PID receipt.
        if running_app::is_running(&self.plan.root)? {if let Err(error)=running_app::close(&self.plan.root){errors.push(format!("Cooperative fixture app exit: {error:#}"));}}
        let ended=!running_app::is_running(&self.plan.root)?&&self.old.as_mut().map(|child|child.try_wait().map(|status|status.is_some())).transpose()?.unwrap_or(true)&&self.new.as_ref().map(Watch::ended).transpose()?.unwrap_or(true);
        ensure!(ended,"Owned application has not ended; never force-kill it. Use its normal Exit, then restore-only");
        let _root_lease=platform::acquire_root_lease(&self.plan.root).context("Cannot obtain exclusive root lease for recovery; retry restore-only after coordinator completion")?;
        let recovery=crate::cable_evidence::recovery(&self.plan.root.join("Data"));if recovery!=crate::cable_evidence::Recovery::Clear {errors.push(format!("Owned audio recovery is not clear: {recovery:?}"));}
        let after_audio=audio();match &after_audio {Ok(value)=>if let Err(error)=audio_matches(&self.baseline,value){errors.push(format!("Audio restoration: {error:#}"));},Err(error)=>errors.push(format!("Audio observation: {error:#}"))}
        // Metadata restoration is independent of audio failure once ALL owned writers ended.
        restore_ownership(&self.plan,&platform::Snapshot::capture()?.trial_record())?;
        let snapshot=platform::Snapshot::trial_from_record(&self.plan.registry)?;
        if let Err(error)=snapshot.trial_restore_all(){errors.push(format!("Registry restoration: {error:#}"));}
        let restored=platform::Snapshot::capture()?.trial_record();if restored!=self.plan.registry{errors.push("Selected raw registry values differ after restoration".into());}
        let name=format!("cleanup-{}",operations::nonce());event(&self.plan.run,&name,serde_json::json!({"nonce":self.plan.nonce,"plan_sha256":self.plan_sha,"errors":errors,"registry_after":restored,"audio_after":after_audio.ok(),"helper_ended":helper_ended,"owned_apps_ended":ended,"scalar_tolerance":0.001}))?;
        self.armed=false;ensure!(errors.is_empty(),"Trial cleanup requires recovery: {}",errors.join("; "));Ok(())
    }
}
impl Drop for Trial {fn drop(&mut self){if self.armed&&!self.cleanup_attempted {if let Err(error)=self.cleanup(){eprintln!("LIVE TRIAL RECOVERY REQUIRED: {error:#}; use the pinned restore-only command for {}",self.plan.run.display());}}}}

fn trial_body(trial:&mut Trial)->Result<()> {
    let root=&trial.plan.root;platform::register(root,"1.0.3",false,((fs::metadata(root.join("MaxiSoundSet.exe"))?.len()+fs::metadata(root.join("Uninstall.exe"))?.len())/1024) as u32)?;
    event(&trial.plan.run,"registration-pointed",serde_json::json!({"selected_values":platform::Snapshot::capture()?.trial_record()}))?;
    let old=Command::new(root.join("MaxiSoundSet.exe")).current_dir(root).spawn()?;let old_pid=old.id();trial.old=Some(old);
    let old_watch=observe(old_pid,&root.join("MaxiSoundSet.exe"))?.context("Old app image not confirmed")?;
    event(&trial.plan.run,"old-started",serde_json::json!({"pid":old_pid,"image":root.join("MaxiSoundSet.exe"),"activation_marker":trial.plan.run.join("start-helper.json"),"manual_deadline_seconds":180}))?;
    let marker=trial.plan.run.join("start-helper.json");let deadline=Instant::now()+Duration::from_secs(180);
    while !marker.try_exists()? {ensure!(!old_watch.ended()?,"Old app exited before manual active-engine observation");ensure!(Instant::now()<deadline,"Manual active-engine confirmation timed out");std::thread::sleep(Duration::from_millis(100));}
    let receipt:Activation=shared::read_json(&marker)?;ensure!(receipt.nonce==trial.plan.nonce&&receipt.old_pid==old_pid&&receipt.active&&receipt.windows_mode&&receipt.target==0&&!receipt.cua_evidence.starts_with("REPLACE"),"Invalid manual CUA activation receipt");
    let config=settings(&root.join("Data/settings.json"))?;configuration(&config,&trial.plan.physical)?;ensure!(config["was_running"]==true&&!old_watch.ended()?,"Old app must be running the configured Windows engine");
    event(&trial.plan.run,"before-handoff",serde_json::json!({"configuration":config,"data_files":files(&root.join("Data"),&root.join("Data"))?,"activation":receipt,"audio_active":audio()?}))?;
    let log=fs::OpenOptions::new().write(true).create_new(true).open(trial.plan.run.join("production-helper.log"))?;
    let helper=Command::new(&trial.plan.helper).arg("--update-root").arg(root).arg("--update-from-exe").arg(root.join("MaxiSoundSet.exe")).arg("--update-version").arg("1.0.4").arg("--update-token").arg(&trial.plan.nonce)
        .arg("--update-size").arg(fs::metadata(&trial.plan.helper)?.len().to_string()).arg("--update-sha256").arg(SETUP_SHA).env("TEMP",&trial.plan.temp).env("TMP",&trial.plan.temp).current_dir(&trial.plan.run).creation_flags(0x08000000)
        .stdin(Stdio::null()).stdout(Stdio::from(log.try_clone()?)).stderr(Stdio::from(log)).spawn()?;
    let helper_pid=helper.id();trial.helper=Some(helper);event(&trial.plan.run,"helper-started",serde_json::json!({"pid":helper_pid,"image":trial.plan.helper}))?;
    let helper_dir=trial.plan.helper.parent().context("Missing helper directory")?;let ready_path=helper_dir.join("ready.json");let deadline=Instant::now()+Duration::from_secs(14);
    while !ready_path.try_exists()? {ensure!(trial.helper.as_mut().unwrap().try_wait()?.is_none(),"Production helper exited before readiness");ensure!(Instant::now()<deadline,"Production readiness timed out");std::thread::sleep(Duration::from_millis(10));}
    let ready:shared::Health=shared::read_json(&ready_path)?;ensure!(ready.pid==helper_pid&&ready.token==trial.plan.nonce&&ready.version=="1.0.4"&&shared::same(&ready.executable,&trial.plan.helper),"Production readiness identity differs");
    observe(helper_pid,&trial.plan.helper)?.context("Helper process image not confirmed")?;
    publish(&helper_dir.join("accepted.json"),&ready)?;event(&trial.plan.run,"accepted",serde_json::json!({"pid":helper_pid,"token":trial.plan.nonce}))?;
    let health_path=root.join(format!(".maxi-update-{}/health.json",trial.plan.nonce));let result_path=helper_dir.join("result.json");let deadline=Instant::now()+Duration::from_secs(90);let mut captured=false;
    loop {if !captured&&health_path.try_exists()? {let health:shared::Health=shared::read_json(&health_path)?;
            ensure!(health.token==trial.plan.nonce&&health.version=="1.0.4"&&shared::same(&health.executable,&root.join("MaxiSoundSet.exe")),"Authentic app health identity differs");
            trial.new=Some(observe(health.pid,&root.join("MaxiSoundSet.exe"))?.context("New app PID/image not confirmed")?);publish(&trial.plan.run.join("observed-health.json"),&health)?;captured=true;}
        if trial.helper.as_mut().unwrap().try_wait()?.is_some(){break;}ensure!(Instant::now()<deadline,"Production helper exceeded completion deadline");std::thread::sleep(Duration::from_millis(10));}
    ensure!(trial.helper.as_mut().unwrap().wait()?.success(),"Production helper exited with failure");let result:shared::ResultEnvelope=shared::read_json(&result_path)?;
    ensure!(captured&&old_watch.ended()?&&trial.new.as_ref().is_some_and(|watch|matches!(watch.ended(),Ok(false))),"Authentic old-exit/new-live health was not observed");
    ensure!(result.token==trial.plan.nonce&&result.result.status==shared::UpdateStatus::Updated&&result.result.version=="1.0.4"&&result.result.backup_path.is_none(),"Production helper did not commit Updated");
    verify(&fs::read(root.join("MaxiSoundSet.exe"))?,APP_SHA)?;let (_,manifest)=shared::validate_target(root,&root.join("MaxiSoundSet.exe"))?;ensure!(manifest.version=="1.0.4","New manifest version differs");
    ensure!(!root.join(format!(".maxi-update-{}",trial.plan.nonce)).exists()&&fs::read(root.join("Data/preserve.bin"))?==SENTINEL,"Commit stage/sentinel differs");
    configuration(&settings(&root.join("Data/settings.json"))?,&trial.plan.physical)?;let after=audio()?;audio_matches(&trial.baseline,&after)?;
    for (path,expected) in &trial.plan.sources{verify(&fs::read(path)?,expected)?;}
    event(&trial.plan.run,"updated-observed",serde_json::json!({"result":result,"audio_after_handoff":after,"settings":settings(&root.join("Data/settings.json"))?,"download_or_launch_verified_exercised":false,"authentic_helper_and_app_exercised":true}))?;Ok(())
}

#[test]
#[ignore="LIVE global registration and authentic app/helper trial: requires explicit user permission, trusted plan hash and nonce consent"]
fn execute_prepared_trial()->Result<()> {
    let (plan,plan_sha)=load_plan()?;ensure!(std::env::var("MAXI_LIVE_TRIAL_CONSENT").ok().as_deref()==Some(format!("allow-owned-live-trial:{}",plan.nonce).as_str()),"Explicit reviewed trial consent is required");
    let _lease=platform::acquire_root_lease(&plan.run.join("Coordinator"))?;let action=std::env::var("MAXI_LIVE_TRIAL_ACTION").unwrap_or_else(|_|"trial".into());ensure!(action=="trial"||action=="restore-only","Unknown trial action");
    // Serialize the real install's coordinators without writing its files.
    // The helper uses the separate trial root; never hold that lease during handoff.
    let _original_lease=platform::acquire_root_lease(&plan.original_registered_root)?;
    let journal_path=plan.run.join("restore-journal.json");
    if action=="restore-only" {let journal:Journal=shared::read_json(&journal_path)?;ensure!(journal.nonce==plan.nonce&&journal.plan_sha256==plan_sha&&journal.registry==plan.registry,"Restore journal does not match trusted plan");
        let mut trial=Trial{plan,plan_sha,baseline:journal.audio,old:None,helper:None,new:None,armed:true,cleanup_attempted:false};return trial.cleanup();}
    ensure!(!journal_path.exists(),"This trial was already started; use restore-only rather than replaying it");instance_absent()?;physical(&plan.physical)?;
    helper_quiet(&plan.helper)?;
    verify(&fs::read(owned(&plan.original_dev)?)?,APP_SHA)?;for (path,expected) in &plan.sources{verify(&fs::read(owned(path)?)?,expected)?;}
    ensure!(platform::Snapshot::capture()?.trial_record()==plan.registry,"Real selected registry state changed since preparation; prepare/review a fresh plan");
    ensure!(files(&plan.root,&plan.root)?==plan.initial_files,"Prepared fixture changed before execution");verify(&fs::read(&plan.helper)?,SETUP_SHA)?;
    let baseline=audio()?;publish(&journal_path,&Journal{nonce:plan.nonce.clone(),plan_sha256:plan_sha.clone(),registry:plan.registry.clone(),audio:baseline.clone()})?;
    let mut trial=Trial{plan,plan_sha,baseline,old:None,helper:None,new:None,armed:true,cleanup_attempted:false};
    let outcome=trial_body(&mut trial);let cleanup=trial.cleanup();
    event(&trial.plan.run,"final-result",serde_json::json!({"updated_flow_passed":outcome.is_ok(),"cleanup_passed":cleanup.is_ok(),"flow_error":outcome.as_ref().err().map(|error|format!("{error:#}")),"cleanup_error":cleanup.as_ref().err().map(|error|format!("{error:#}")),"original_dev_restart_still_requires_root_verification":true}))?;
    outcome?;cleanup
}

#[test]
fn trusted_plan_hash_and_schema_guards_are_pure() {
    let original=b"reviewed plan";assert!(verify(original,&sha(original)).is_ok());assert!(verify(b"changed plan",&sha(original)).is_err());
    assert!(serde_json::from_str::<Plan>(r#"{"schema":1,"arbitrary_registry_key":"unrelated"}"#).is_err());
    let good=Audio{roles:vec!["a".into();3],endpoints:BTreeMap::from([("a".into(),(0.5f32.to_bits(),false))])};let mut rounded=good.clone();rounded.endpoints.get_mut("a").unwrap().0=0.5005f32.to_bits();assert!(audio_matches(&good,&rounded).is_ok());rounded.endpoints.get_mut("a").unwrap().1=true;assert!(audio_matches(&good,&rounded).is_err());
}

#[test]
fn mixed_recovery_progress_is_allowed_but_stale_values_are_rejected()->Result<()> {
    let root=std::env::temp_dir().join(format!("pure-trial-journal-{}",operations::nonce()));let _scope=platform::TestScope::new(&root,false)?;
    platform::register(&root.join("Original"),"1.0.3",true,123)?;let mut registry=platform::Snapshot::capture()?.trial_record();registry["existed"]=serde_json::json!(true);
    let plan=Plan{schema:1,nonce:"0".repeat(32),run:root.clone(),root:root.join("App"),temp:root.join("Temp"),helper:root.join("Setup.exe"),controller:root.join("Controller.exe"),controller_sha256:"0".repeat(64),original_dev:root.join("Original/MaxiSoundSet.exe"),original_registered_root:root.join("Original"),physical:"fixture".into(),registry:registry.clone(),initial_files:BTreeMap::new(),sources:BTreeMap::new()};
    let old=expected_registration(&plan,"1.0.3")?;let new=expected_registration(&plan,"1.0.4")?;let mut mixed=registry;
    for index in 0..9 {if index%3==1{mixed["values"][index]["value"]=old["values"][index]["value"].clone();}if index%3==2{mixed["values"][index]["value"]=new["values"][index]["value"].clone();}}
    mixed["values"][9]["value"]=serde_json::Value::Null;restore_ownership(&plan,&mixed)?;
    let mut stale=mixed.clone();stale["values"][2]["value"]=raw_string("C:\\unrelated-new-install");assert!(restore_ownership(&plan,&stale).is_err());
    let mut stale=mixed.clone();stale["values"][9]["value"]=raw_string("unrelated startup command");assert!(restore_ownership(&plan,&stale).is_err());
    mixed["values"][2]["value"]["kind"]=serde_json::json!(3);assert!(restore_ownership(&plan,&mixed).is_err());Ok(())
}
