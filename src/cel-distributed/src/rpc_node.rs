//! Explicit TCP node bootstrap for the RPC/VM bridge. Validation is
//! side-effect free; start alone reads credentials, registers and connects.
use std::net::{SocketAddr,Ipv4Addr};
use std::time::{Duration,Instant};
use crate::{cookie::Cookie,discovery::DiscoveryClient,manager::{NodeManager,ManagerConfig,Error},node::{NodeName,NodeIdentity,NodeEvent},rpc};
#[path="node_maintenance.rs"]
mod maintenance;
pub use maintenance::{DiscoveryRecovery,NodeControl,RegistrationInfo,RegistrationObserver,ReconnectConfig};
#[derive(Clone,Debug)]
pub struct Config{
 pub name:String,pub peer:String,pub accept:bool,pub discovery:SocketAddr,
 pub local_dev:bool,pub cookie_env:Option<String>,pub setup_timeout:Duration,
 pub listen:SocketAddr,pub advertise:Option<SocketAddr>,pub peer_discovery:Option<SocketAddr>,
 pub liveness:rpc::LivenessConfig,
 pub discovery_recovery:DiscoveryRecovery,
 pub reconnect:ReconnectConfig,pub credit:rpc::CreditConfig,pub batch:rpc::BatchConfig,
}
impl Config{
 /// Explicitly choose LocalDev or cookie_env before starting this config.
 pub fn new(name:impl Into<String>,peer:impl Into<String>)->Self{
  Self{name:name.into(),peer:peer.into(),accept:false,discovery:SocketAddr::from((Ipv4Addr::LOCALHOST,45_369)),
   local_dev:false,cookie_env:None,setup_timeout:Duration::from_secs(30),
   listen:SocketAddr::from((Ipv4Addr::LOCALHOST,0)),advertise:None,peer_discovery:None,liveness:rpc::LivenessConfig::default(),discovery_recovery:DiscoveryRecovery::default(),
   reconnect:ReconnectConfig::default(),credit:rpc::CreditConfig::default(),batch:rpc::BatchConfig::default()}
 }
 pub fn validate(&self)->Result<(),String>{
  self.validate_options(false)
 }
 pub fn validate_shell(&self)->Result<(),String>{
  self.validate_options(true)
 }
 fn validate_options(&self,shell:bool)->Result<(),String>{
  self.liveness.validate()?;
  self.discovery_recovery.validate()?;
  self.reconnect.validate()?;self.credit.validate()?;self.batch.validate()?;
  let name=NodeName::parse(&self.name).map_err(|e|e.to_string())?;
  if !shell||!self.peer.is_empty(){
   let peer=NodeName::parse(&self.peer).map_err(|e|e.to_string())?;
   if name==peer{return Err("node cannot connect to itself".into());}
  }
  if self.local_dev&&self.cookie_env.is_some()||!shell&&!self.local_dev&&self.cookie_env.is_none(){return Err("select exactly one of --local-dev or --cookie-env".into());}
  if self.cookie_env.as_ref().is_some_and(|name|name.is_empty()||name.len()>128||!name.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_')){return Err("invalid cookie environment variable name".into());}
  if self.setup_timeout<Duration::from_millis(1){return Err("node setup timeout must be >= 1 ms".into());}
  // Constructors only validate; they do not resolve names or open sockets.
  DiscoveryClient::with_timeout(self.discovery,self.setup_timeout).map_err(|e|e.to_string())?;
  if let Some(address)=self.peer_discovery{DiscoveryClient::for_queries(address,self.setup_timeout).map_err(|e|e.to_string())?;}
  crate::discovery::validate_endpoint(self.listen,true,true).map_err(|e|e.to_string())?;
  if let Some(address)=self.advertise{
   crate::discovery::validate_endpoint(address,false,true).map_err(|e|e.to_string())?;
   if address.is_ipv4()!=self.listen.is_ipv4(){return Err("node listen/advertise address families must agree".into());}
  }else if self.listen.ip().is_unspecified(){return Err("wildcard --node-listen requires --node-advertise IP:PORT".into());}
  if self.local_dev&&(!self.listen.ip().is_loopback()||self.advertise.is_some_and(|address|!address.ip().is_loopback())||self.peer_discovery.is_some_and(|address|!address.ip().is_loopback())){
   return Err("non-loopback node addresses require --cookie-env; --local-dev stays loopback".into());
  }
  Ok(())
 }
 pub fn start(&self)->Result<Node,String>{
  self.start_exported(Vec::new())
 }
 pub fn start_exported(&self,exports:Vec<rpc::ExportSpec>)->Result<Node,String>{
  self.validate()?;
  self.start_node(exports,None)
 }
 pub fn start_shell(&self,cookie:Option<Cookie>)->Result<Node,String>{
  self.validate_shell()?;
  if cookie.is_none()&&!self.local_dev&&self.cookie_env.is_none(){return Err("setcookie() or --cookie-env is required to start this node".into());}
  self.start_node(Vec::new(),cookie)
 }
 fn start_node(&self,exports:Vec<rpc::ExportSpec>,cookie:Option<Cookie>)->Result<Node,String>{
  let identity=NodeIdentity::fresh(NodeName::parse(&self.name).map_err(|e|e.to_string())?).map_err(|e|e.to_string())?;
  let peer=(!self.peer.is_empty()).then(||NodeName::parse(&self.peer)).transpose().map_err(|e|e.to_string())?;
  let (mut config,discovery_cookie)=if let Some(cookie)=cookie{
   let cfg=ManagerConfig::shared_secret(identity.clone(),cookie.clone(),self.listen).map_err(|e|e.to_string())?;
   (cfg,Some(cookie))
  }else if let Some(variable)=&self.cookie_env{
   // Do not put credential bytes in errors, Debug values or node events.
   let mut secret=std::env::var(variable).map_err(|_|format!("cookie environment variable {variable} is missing or not UTF-8"))?.into_bytes();
   let cookie=Cookie::new(&secret);
   for byte in &mut secret{unsafe{std::ptr::write_volatile(byte,0);}}
   std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
   let cookie=cookie.map_err(|_|"cookie must contain 16..=512 bytes")?;
   let cfg=ManagerConfig::shared_secret(identity.clone(),cookie.clone(),self.listen).map_err(|e|e.to_string())?;
   (cfg,Some(cookie))
  }else{(ManagerConfig::local_dev(identity.clone()).map_err(|e|e.to_string())?,None)};
  config.listen=self.listen;config.advertise=self.advertise;
  config.connect_timeout=self.setup_timeout;config.accept_timeout=self.setup_timeout;
  config.transport.read_timeout=self.liveness.timeout+self.liveness.interval;
  let discovery=DiscoveryClient::with_timeout(self.discovery,self.setup_timeout).map_err(|e|e.to_string())?.with_cookie(discovery_cookie.clone());
  let peer_discovery=match self.peer_discovery{Some(address)=>DiscoveryClient::for_queries(address,self.setup_timeout).map_err(|e|e.to_string())?.with_cookie(discovery_cookie),None=>discovery.clone()};
  let mut manager=NodeManager::bind_with_peer_discovery(config,discovery,peer_discovery).map_err(|e|e.to_string())?;
  let deadline=Instant::now()+self.setup_timeout;let mut events=Vec::new();
  let mut leases=Vec::new();
  if let Some(peer)=&peer{
   let connected=loop{
    let report=manager.establish_before(peer,self.accept,deadline);
   events.extend(report.events);
   match report.outcome{
    Ok(connected)=>break connected,
    // Discovery absence is safe to retry. A handshake/write failure is not.
    Err(Error::PeerNotFound) if Instant::now()<deadline=>std::thread::sleep(Duration::from_millis(10)),
    Err(error)=>return Err(error.to_string()),
   }
   };
   leases.push(manager.handoff(peer,connected.connection_id).map_err(|e|e.to_string())?);
  }
  let endpoint=if leases.is_empty(){
   rpc::Endpoint::start_idle(identity,self.liveness.clone(),self.credit.clone(),self.batch.clone())
  }else{
   rpc::Endpoint::start_flow(identity,leases,exports,self.liveness.clone(),self.credit.clone(),self.batch.clone())
  }.map_err(|e|e.to_string())?;
  let local_addr=manager.local_addr();let advertised=manager.advertised_addr();
  let maintenance=maintenance::Maintenance::start(manager,endpoint.handle(),self.discovery_recovery.clone(),peer,self.accept,self.reconnect.clone()).map_err(|_|"node maintenance thread could not start")?;
  Ok(Node{endpoint,maintenance,events,local_addr,advertised})
 }
}
pub struct Node{pub endpoint:rpc::Endpoint,maintenance:maintenance::Maintenance,events:Vec<NodeEvent>,local_addr:SocketAddr,advertised:SocketAddr}
impl Node{
 /// Bootstrap reports. Use take_events for live data-plane transitions.
 pub fn events(&self)->&[NodeEvent]{&self.events}
 pub fn take_events(&self)->rpc::EventBatch{self.endpoint.handle().take_events()}
 pub fn local_addr(&self)->SocketAddr{self.local_addr}
 pub fn registration_info(&self)->RegistrationInfo{self.maintenance.info()}
 pub fn registration_observer(&self)->RegistrationObserver{self.maintenance.observer()}
 pub fn advertised_addr(&self)->Option<SocketAddr>{self.maintenance.info().registered.then_some(self.advertised)}
 pub fn set_cookie(&self,cookie:Cookie)->Result<(),String>{self.maintenance.set_cookie(cookie)}
 pub fn control(&self)->NodeControl{self.maintenance.control()}
 pub fn connect_peer(&self,peer:&NodeName,timeout:Duration)->Result<bool,String>{self.maintenance.connect_peer(peer.clone(),timeout)}
 pub fn disconnect_peer(&self,peer:&NodeName)->Result<bool,String>{self.maintenance.disconnect_peer(peer.clone())}
 pub fn shutdown(&mut self){self.endpoint.shutdown();self.maintenance.shutdown();}
}
impl Drop for Node{fn drop(&mut self){self.shutdown();}}
