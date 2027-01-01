//! Shared direct-execution commands for cel and celc.
use std::io::{self,Read,Write};
use std::path::Path;
use std::time::{Duration,Instant};
use crate::{Diagnostic,Execution,Mode,Options,Runtime,ActorEntry,MAX_SOURCE_BYTES};
use celc_mir::sum_layout::{Value,ValueShape};
#[path="resident_cli.rs"]
mod resident;
#[path="shell_line_editor.rs"]
mod shell_line_editor;
#[path="shell_cli.rs"]
mod shell;
#[path="node_cli.rs"]
mod node;
#[path="node_control.rs"] mod node_control;
#[path="publication_cli.rs"]
mod publication;
#[path="publish_cli.rs"]
mod publish;
#[path="build_cli.rs"]
mod build_cli;
#[path="upgrade_cli.rs"]
mod upgrade_cli;
#[path="doc_cli.rs"]
mod doc_cli;
#[path="test_cli.rs"]
mod test_cli;
#[path="fmt_cli.rs"]
mod fmt_cli;
#[path="fix_cli.rs"]
mod fix_cli;
#[path="grammar_cli.rs"]
mod grammar_cli;
#[path="watch_cli.rs"]
mod watch_cli;
#[path="lsp_cli.rs"]
mod lsp_cli;

pub const USAGE:&str="Direct source execution & project toolchain:
  cel new NAME
  cel get-deps [DIR] [--update] [--json]     fetch Registry/Git/path deps & write cel.lock
  cel compile [DIR] [-o DIR] [--debug-info] [--deterministic] [--force] [-v] [--json]
  cel pack [DIR] [--out FILE.cpl] [--json]   single-file VM library package (.cpl)
  cel escriptize [DIR] [--out FILE.cps] [--json] executable script package (.cps)
  cel bundle-exe [DIR] [--out FILE] [--base-binary PATH] [--json] standalone executable (CELX1)
  cel release [DIR] [--dev-key|--key FILE] [--from OLD] [--batch BATCH.conf] [--check] [--json]
  cel upgrade [DIR] [--dev-key|--key FILE] [--from OLD] [--batch BATCH.conf] [--check] [--json]
  cel doc [DIR] [--out OUT_DIR] [--json]     generate Markdown API docs from //! & /// comments
  cel fmt FILE.cer|- [--style erlang|rust] [--check] [--write]  lossless whitespace formatting
  cel fix [PATH] [--style erlang|rust] [--check] [--json]       safe mechanical style fixer
  cel grammar [--ebnf|--json|--textmate]                        emit canonical grammar synced with lexer
  cel watch [DIR] [--interval-ms N] [--ext EXT] [--once]        watch files and emit NDJSON events
  cel test [PATH] [--filter PAT] [--allow-io] [--json] run .cer unit tests (test_* / *_test / main)
  cel run FILE.cer|FILE.cpl|FILE.cps [--json] [--timeout-ms N] [--grace-ms N] [-- APP_ARGS...]
  cel run - [--json]
  cel eval CODE [--json] [--timeout-ms N]
  cel eval --stdin [--program] [--json]
  cel eval --batch [--json]                 persistent NDJSON eval worker (fresh VM per line)
  cel run-project ROOT_DIR ENTRY_MODULE [--json] [--grace-ms N] [-- APP_ARGS...]
  cel serve FILE.cer --actor NAME [--check] [--request 'Handler(constants)']
  cel serve-node FILE.cer --actor NAME --export NAME --export-handler HANDLER ...
  cel publish --help        multi-entry services and coordinated node batches
  cel shell [--module-root DIR] [--json] [--check] [--timeout-ms N]
            [--node NAME [--connect PEER | --accept PEER]]
Options: --memory-bytes N --output-bytes N --max-depth N
  --max-atoms N              process-wide Atom name limit (default 1048576)
  --max-actors N --mailbox-capacity N   local Actor group limits (1048576/unbounded)
  --workers N               scheduler worker threads (default: CPU logical cores)
  -pa DIR / -pz DIR        prepend / append a module search directory (repeatable)
  --observer IP:PORT       serve the live VM Observer over HTTP and WebSocket
  --service                trusted long-running run/run-project entry
  --control-handler Actor::Handler    repeatable service control allowlist
  --request-timeout-ms N    bounded service business turn, 1..86400000 (30000)
  --service-status-ms N     live service JSON on stderr, 100..60000 (off)
  --control-stdin           serve-node local :info/:stop input (off; EOF is ignored)
  --async                  legacy explicit snippet mode (suspension is inferred)
  --actor NAME --handler NAME_OR_ID [--arg CONSTANT]...
  --allow-env NAME          expose a named environment variable to os:getenv (repeatable)
  --allow-port CMD          allow spawning external port command CMD (repeatable; `*` for dev)
  --max-ports N             maximum concurrent external port processes (default 32)
  --io-root DIR             set file I/O root directory (default: .); I/O is enabled by default
  --no-io                   disable file and network I/O (--allow-io is kept for compatibility)
  --check                  compile/verify only, without starting the VM
  --grace-ms N             run/serve-node shutdown grace, 1..600000 (default 5000)
  -- APP_ARGS...           startup strings for run/run-project/serve/serve-node
  --node NAME --connect PEER | --accept PEER
  --discovery IP:PORT       local registration registry (default 127.0.0.1:45369)
  --peer-discovery IP:PORT  peer host registry for lookup (defaults to --discovery)
  --node-listen IP:PORT     distribution listener (default 127.0.0.1:0)
  --node-advertise IP:PORT  concrete published endpoint; port 0 inherits bound port
  --local-dev | --cookie-env VAR   explicit node admission policy
  --node-timeout-ms N       setup timeout, 1..60000 (default 30000)
  --node-heartbeat-ms N     heartbeat interval, 250..10000 (default 5000)
  --node-dead-ms N          liveness timeout, >=3 intervals (default 20000)
  --node-reg-retry-ms N     local discovery recovery delay (default 100)
  --node-reg-retry-max-ms N maximum recovery delay (default 5000)
  --no-node-reconnect      stop serve-node when its peer disconnects
  --node-reconnect-ms N    initial reconnect delay (default 100)
  --node-reconnect-max-ms N maximum reconnect delay (default 5000)
  --node-reconnect-attempt-ms N per-attempt deadline (default 500)
  --node-credit-frames N   receive credit, >=1 (default 64)
  --node-credit-bytes N    receive byte credit, >=1 MiB (default 4 MiB)
  --node-batch-messages N  gather-write bound, 1..512 (default 8)
  --node-batch-bytes N     gather-write bound, >=1 MiB (default 1 MiB)
  --max-requests N          serve-node exits after N remote requests
  --spawn-bundle FILE.cpr   preinstalled signed release package (repeatable; .arb compatible)
  --spawn-trust ID=PUBFILE  trusted Ed25519 public key (repeatable)
  --spawn-allow ENTRY       explicitly permitted signed entry (repeatable)
  --spawn-min-counter N     signed release counter floor (default 1)
  --spawn-capacity N        total live spawned roots, >=1 (default 32)
  --upgrade-bundle FILE.cpr signed replacement (.arb compatible); serve :upgrade, serve-node/run --service watch
  --upgrade-trust ID=PUBFILE trusted publisher Ed25519 key (repeatable)
  --upgrade-entry ENTRY     selected signed source entry
  --upgrade-min-counter N   publisher counter floor (default 1)
  --schema-version N        run/serve/serve-node contract schema (default 1)
  --upgrade-spawn           upgrade the selected installed spawn entry's pool
eval returns the final expression; --program expects parameterless main.
run resolves bundled standard-library imports; use run-project for project modules.
async main is detected automatically. run/eval Actor calls use fresh state.
serve retains Actor state; input is one Handler(constants) per line, output is NDJSON.
serve --check accepts repeated --request checks and never starts a VM.
shell retains bindings/functions/types and captured callbacks across commands; suspension is implicit.
shell --module-root DIR resolves modules loaded with load(\"app.math\") from DIR (default: .).
load() with a module name and reload() check modules before replacement.
Use help() for session commands, and begin/end to group lines.
Async calls and Shell submissions have a 30s default deadline; FFI is pending.";
pub fn recognizes(command:&str)->bool{matches!(command,"run"|"eval"|"run-project"|"serve"|"serve-node"|"shell"|"publish"|"release"|"upgrade"|"doc"|"test"|"fmt"|"fix"|"grammar"|"watch"|"lsp"|"crash-dump")||build_cli::recognizes(command)}
pub(crate) fn service_publication_report(result:crate::Result<crate::resident::Publication>){if let Ok(text)=publication::report(result){eprintln!("{text}");}}
struct Arguments{
 command:String,input:Vec<String>,stdin:bool,batch:bool,program:bool,json:bool,options:Options,
 runtime:Runtime,
 serve_actor:Option<String>,timeout_ms:Option<u64>,request_checks:Vec<String>,module_root:Option<std::path::PathBuf>,
 export:Option<String>,export_handlers:Vec<String>,max_requests:Option<u64>,
 spawn:crate::spawn::Options,
 upgrade:Option<crate::spawn::Options>,
 schema_version:u32,
 upgrade_spawn:bool,
 control_stdin:bool,
 max_atoms:Option<usize>,
}
fn arguments(args:&[String])->std::result::Result<Arguments,String>{
 let command=args.first().filter(|command|recognizes(command)).ok_or(USAGE)?.clone();
 let mut result=Arguments{command,input:Vec::new(),stdin:false,batch:false,program:false,json:false,options:Options::default(),runtime:Runtime::default(),serve_actor:None,timeout_ms:None,request_checks:Vec::new(),module_root:None,export:None,export_handlers:vec![],max_requests:None,spawn:Default::default(),upgrade:None,schema_version:1,upgrade_spawn:false,control_stdin:false,max_atoms:None};
 let mut actor=None;let mut handler=None;let mut call_args=Vec::new();let mut io_root=None;let mut exposed_env=std::collections::HashMap::new();let mut allow_io=true;let mut allowed_ports:Vec<String>=Vec::new();let mut max_ports:usize=32;
 let mut node_name=None;let mut peer=None;let mut accepting=false;let mut discovery=None;let mut cookie_env=None;let mut local_dev=false;let mut node_timeout=None;
 let mut node_listen=None;let mut node_advertise=None;let mut peer_discovery=None;
 let mut heartbeat=None;let mut node_dead=None;
 let mut reg_retry=None;let mut reg_retry_max=None;
 let mut no_reconnect=false;let mut reconnect=None;let mut reconnect_max=None;let mut reconnect_attempt=None;
 let mut credit_frames=None;let mut credit_bytes=None;let mut batch_messages=None;let mut batch_bytes=None;
 let mut spawn_requested=false;let mut spawn_counter_set=false;let mut spawn_capacity_set=false;
 let mut upgrade_counter_set=false;
 let mut schema_set=false;
 let mut index=1;let mut positional=false;let mut startup=Vec::new();let mut grace_set=false;
 while index<args.len(){
  let value=&args[index];
  if !positional&&value=="--"{
   let required=if result.command=="run-project"{2}else{1};
   if matches!(result.command.as_str(),"run"|"run-project"|"serve"|"serve-node")&&result.input.len()==required{
    startup.extend_from_slice(&args[index+1..]);break;
   }
   positional=true;index+=1;continue;
  }
  if !positional&&(value.starts_with("--")||matches!(value.as_str(),"-pa"|"-pz")){
   match value.as_str(){
    "--max-atoms"=>{
      if result.max_atoms.is_some(){return Err("duplicate --max-atoms".into());}
      index+=1;let limit=args.get(index).ok_or("--max-atoms requires a positive integer")?.parse::<usize>().map_err(|_|"invalid --max-atoms")?;
      celc_mir::atom::validate_limit(limit).map_err(|e|e.to_string())?;result.max_atoms=Some(limit);
     },
     "--json"=>result.json=true,"--stdin"=>result.stdin=true,"--batch"=>{result.batch=true;result.json=true;},"--program"=>result.program=true,
    "-pa"|"-pz"=>{
     index+=1;let dir=std::path::PathBuf::from(args.get(index).ok_or("code path option requires a directory")?);
     if value=="-pa"{result.runtime.code_path.prepend.push(dir)}else{result.runtime.code_path.append.push(dir)}
    }
    "--observer"=>{index+=1;let addr=args.get(index).ok_or("--observer requires IP:PORT")?.parse().map_err(|_|"invalid Observer listen address")?;
     if result.runtime.observer.replace(addr).is_some(){return Err("duplicate --observer".into());}}
    "--async"=>result.runtime.async_snippet=true,"--allow-io"=>allow_io=true,"--no-io"=>allow_io=false,"--check"=>result.runtime.check_only=true,"--warn-unused"=>result.runtime.warn_unused=true,
    "--service"=>{if result.runtime.service.is_some(){return Err("duplicate --service".into());}result.runtime.service=Some(Default::default());},
    "--control-stdin"=>{if result.control_stdin{return Err("duplicate --control-stdin".into());}result.control_stdin=true;},
    "--service-status-ms"=>{
     if result.runtime.service_status_interval.is_some(){return Err("duplicate --service-status-ms".into());}index+=1;
     let ms=args.get(index).ok_or("--service-status-ms requires 100..60000")?.parse::<u64>().map_err(|_|"invalid service status interval")?;
     if ms<100{return Err("service status interval must be >= 100 ms".into());}
     result.runtime.service_status_interval=Some(Duration::from_millis(ms));
    },
    "--control-handler"|"--request-timeout-ms"=>{
     index+=1;let argument=args.get(index).ok_or_else(||format!("{value} requires a value"))?;
     let service=result.runtime.service.as_mut().ok_or("put --service before service options")?;
     if value=="--control-handler"{service.control_handlers.push(argument.clone());}
     else{let ms=argument.parse::<u64>().map_err(|_|"invalid service request timeout")?;if ms==0{return Err("service request timeout must be positive".into());}service.request_timeout=Duration::from_millis(ms);}
    },
    "--grace-ms"=>{
     if grace_set{return Err("duplicate --grace-ms".into());}grace_set=true;index+=1;
     let number=args.get(index).ok_or("--grace-ms requires 1..600000")?.parse::<u64>().map_err(|_|"invalid shutdown grace")?;
     if number==0||number>600000{return Err("--grace-ms requires 1..600000".into());}
     result.runtime.shutdown_grace=Duration::from_millis(number);
    },
    "--local-dev"=>{if local_dev{return Err("duplicate --local-dev".into());}local_dev=true;},
    "--no-node-reconnect"=>{if no_reconnect{return Err("duplicate --no-node-reconnect".into());}no_reconnect=true;},
    "--upgrade-spawn"=>{if result.upgrade_spawn{return Err("duplicate --upgrade-spawn".into());}result.upgrade_spawn=true;},
    "--schema-version"=>{
     if schema_set{return Err("duplicate --schema-version".into());}schema_set=true;index+=1;
     result.schema_version=args.get(index).ok_or("--schema-version requires a positive u32")?.parse().map_err(|_|"invalid Schema version")?;
     if result.schema_version==0{return Err("Schema version must be positive".into());}
    },
    "--upgrade-bundle"|"--upgrade-trust"|"--upgrade-entry"|"--upgrade-min-counter"=>{
     index+=1;let argument=args.get(index).ok_or_else(||format!("{value} requires a value"))?;
     let upgrade=result.upgrade.get_or_insert_with(Default::default);
     match value.as_str(){
      "--upgrade-bundle"=>{if !upgrade.bundles.is_empty(){return Err("duplicate --upgrade-bundle".into());}upgrade.bundles.push(argument.into());},
      "--upgrade-entry"=>{if !upgrade.allow.is_empty(){return Err("duplicate --upgrade-entry".into());}upgrade.allow.insert(argument.clone());},
      "--upgrade-trust"=>{let(id,path)=argument.split_once('=').ok_or("--upgrade-trust requires ID=PUBLIC_KEY_FILE")?;upgrade.trusted.push((id.into(),path.into()));},
      _=>{if upgrade_counter_set{return Err("duplicate --upgrade-min-counter".into());}upgrade_counter_set=true;upgrade.minimum_counter=argument.parse().map_err(|_|"invalid publisher counter floor")?;},
     }
    },
    "--spawn-bundle"|"--spawn-trust"|"--spawn-allow"=>{
     spawn_requested=true;index+=1;let argument=args.get(index).ok_or_else(||format!("{value} requires a value"))?;
     match value.as_str(){
      "--spawn-bundle"=>{result.spawn.bundles.push(argument.into());},
      "--spawn-allow"=>{if !result.spawn.allow.insert(argument.clone()){return Err("duplicate allowed spawn entry".into());}},
      _=>{let(key,path)=argument.split_once('=').ok_or("--spawn-trust requires KEY_ID=PUBLIC_KEY_FILE")?;
       result.spawn.trusted.push((key.into(),path.into()));},
     }
    },
    "--spawn-min-counter"|"--spawn-capacity"=>{
     spawn_requested=true;index+=1;let number=args.get(index).ok_or_else(||format!("{value} requires an integer"))?.parse::<u64>().map_err(|_|format!("invalid {value}"))?;
     if value=="--spawn-min-counter"{if spawn_counter_set{return Err(format!("duplicate {value}"));}spawn_counter_set=true;result.spawn.minimum_counter=number;}
     else{if spawn_capacity_set{return Err(format!("duplicate {value}"));}spawn_capacity_set=true;result.spawn.capacity=usize::try_from(number).map_err(|_|"spawn capacity is too large")?;}
    },
    "--node"|"--connect"|"--accept"|"--discovery"|"--peer-discovery"|"--node-listen"|"--node-advertise"|"--cookie-env"|"--export"|"--export-handler"=>{
     index+=1;let argument=args.get(index).ok_or_else(||format!("{value} requires a value"))?.clone();
     match value.as_str(){
      "--node"=>if node_name.replace(argument).is_some(){return Err("duplicate --node".into());},
      "--connect"|"--accept"=>{if peer.replace(argument).is_some(){return Err("select one --connect or --accept peer".into());}accepting=value=="--accept";},
      "--discovery"=>if discovery.replace(argument).is_some(){return Err("duplicate --discovery".into());},
      "--peer-discovery"=>if peer_discovery.replace(argument).is_some(){return Err("duplicate --peer-discovery".into());},
      "--node-listen"=>if node_listen.replace(argument).is_some(){return Err("duplicate --node-listen".into());},
      "--node-advertise"=>if node_advertise.replace(argument).is_some(){return Err("duplicate --node-advertise".into());},
      "--cookie-env"=>if cookie_env.replace(argument).is_some(){return Err("duplicate --cookie-env".into());},
      "--export"=>if result.export.replace(argument).is_some(){return Err("duplicate --export".into());},
      "--export-handler"=>{result.export_handlers.push(argument);},
      _=>unreachable!(),
     }
    },
    "--actor"|"--handler"|"--arg"|"--io-root"|"--allow-env"|"--allow-port"|"--request"|"--module-root"=>{
     index+=1;let argument=args.get(index).ok_or_else(||format!("{value} requires a value"))?.clone();
     match value.as_str(){
      "--actor"=>{if actor.replace(argument).is_some(){return Err("duplicate --actor".into());}},
      "--handler"=>{if handler.replace(argument).is_some(){return Err("duplicate --handler".into());}},
      "--arg"=>{call_args.push(argument);},
      "--allow-env"=>{
       if argument.is_empty()||argument.contains(['=', '\0']){return Err("invalid environment variable name".into());}
       if let Ok(value)=std::env::var(&argument){exposed_env.insert(argument.to_owned(),value);}
      }
      "--allow-port"=>{
       if argument.is_empty()||argument.contains('\0'){return Err("invalid port command name".into());}
       allowed_ports.push(argument);
      }
      "--io-root"=>io_root=Some(std::path::PathBuf::from(argument)),
      "--module-root"=>{if result.module_root.replace(std::path::PathBuf::from(argument)).is_some(){return Err("duplicate --module-root".into());}},
      "--request"=>{result.request_checks.push(argument);},
      _=>unreachable!(),
     }
    },
    "--timeout-ms"|"--memory-bytes"|"--output-bytes"|"--max-depth"|"--max-actors"|"--max-ports"|"--mailbox-capacity"|"--workers"|"--schedulers"|"--node-timeout-ms"|"--node-heartbeat-ms"|"--node-dead-ms"|"--node-reg-retry-ms"|"--node-reg-retry-max-ms"|"--max-requests"|"--node-reconnect-ms"|"--node-reconnect-max-ms"|"--node-reconnect-attempt-ms"|"--node-credit-frames"|"--node-credit-bytes"|"--node-batch-messages"|"--node-batch-bytes"=>{
     index+=1;
     let number=args.get(index).ok_or_else(||format!("{value} requires a positive integer"))?
      .parse::<u64>().map_err(|_|format!("{value} requires a positive integer"))?;
     if number==0{return Err(format!("{value} requires a positive integer"));}
     match value.as_str(){
      "--timeout-ms"=>{
       result.timeout_ms=Some(number);
       if !matches!(result.command.as_str(),"serve"|"serve-node"|"shell"){result.options.deadline=Some(Instant::now().checked_add(Duration::from_millis(number)).ok_or("timeout is too large")?);}
      },
      "--memory-bytes"=>result.options.max_memory_bytes=usize::try_from(number).map_err(|_|"memory limit is too large")?,
      "--output-bytes"=>result.options.max_output_bytes=usize::try_from(number).map_err(|_|"output limit is too large")?,
      "--max-depth"=>result.options.max_depth=usize::try_from(number).map_err(|_|"depth limit is too large")?,
      "--max-actors"=>result.runtime.max_actors=usize::try_from(number).map_err(|_|"Actor limit is too large")?,
      "--max-ports"=>max_ports=usize::try_from(number).map_err(|_|"port limit is too large")?,
      "--mailbox-capacity"=>result.runtime.mailbox_capacity=usize::try_from(number).map_err(|_|"mailbox limit is too large")?,
      "--workers"|"--schedulers"=>result.runtime.schedulers=usize::try_from(number).map_err(|_|"worker count is too large")?,
      "--node-timeout-ms"=>node_timeout=Some(number),
      "--node-heartbeat-ms"=>heartbeat=Some(number),
      "--node-dead-ms"=>node_dead=Some(number),
      "--node-reg-retry-ms"=>reg_retry=Some(number),
      "--node-reg-retry-max-ms"=>reg_retry_max=Some(number),
      "--node-reconnect-ms"=>if reconnect.replace(number).is_some(){return Err(format!("duplicate {value}"));},
      "--node-reconnect-max-ms"=>if reconnect_max.replace(number).is_some(){return Err(format!("duplicate {value}"));},
      "--node-reconnect-attempt-ms"=>if reconnect_attempt.replace(number).is_some(){return Err(format!("duplicate {value}"));},
      "--node-credit-frames"=>if credit_frames.replace(number).is_some(){return Err(format!("duplicate {value}"));},
      "--node-credit-bytes"=>if credit_bytes.replace(number).is_some(){return Err(format!("duplicate {value}"));},
      "--node-batch-messages"=>if batch_messages.replace(number).is_some(){return Err(format!("duplicate {value}"));},
      "--node-batch-bytes"=>if batch_bytes.replace(number).is_some(){return Err(format!("duplicate {value}"));},
      "--max-requests"=>result.max_requests=Some(number),
      _=>unreachable!(),
     }
    },
    "--help"=>return Err(USAGE.into()),_=>return Err(format!("unknown option {value}\n{USAGE}")),
   }
  }else{result.input.push(value.clone());}
  index+=1;
 }
 let valid=match result.command.as_str(){
  "run"=>result.input.len()==1&&!result.stdin&&!result.program,
  "eval"=>(result.batch&&!result.stdin&&!result.program&&result.input.is_empty())||(result.stdin&&result.input.is_empty())||(!result.stdin&&result.input.len()==1),
  "run-project"=>result.input.len()==2&&!result.stdin&&!result.program,
  "serve"|"serve-node"=>result.input.len()==1&&result.input[0]!="-"&&!result.stdin&&!result.program&&!result.runtime.async_snippet,
  "shell"=>result.input.is_empty()&&!result.stdin&&!result.program&&!result.runtime.async_snippet,
  _=>false,
 };
 if !valid{return Err(USAGE.into());}
 if result.runtime.observer.is_some()&&!matches!(result.command.as_str(),"run"|"run-project"|"serve"|"serve-node"){return Err("--observer requires run, run-project, serve or serve-node".into());}
 for var in ["CEL_CODE_PATH","UCELL_CODE_PATH"]{
  if let Some(paths)=std::env::var_os(var){result.runtime.code_path.append.extend(std::env::split_paths(&paths).filter(|p|!p.as_os_str().is_empty()));}
 }
 if matches!(result.command.as_str(),"run"|"serve"|"serve-node")&&result.input.first().is_some_and(|f|f!="-"){
  result.runtime.code_root=result.input.first().and_then(|f|Path::new(f).parent()).map(|p|if p.as_os_str().is_empty(){Path::new(".")}else{p}.to_path_buf());
 }
 if result.runtime.service.is_some()&&(!matches!(result.command.as_str(),"run"|"run-project")||actor.is_some()){return Err("--service supports run/run-project without --actor".into());}
 if result.command=="serve-node"{crate::service_status::validate_resident(&result.runtime)}else{crate::service_status::validate(&result.runtime)}.map_err(|errors|errors[0].message.clone())?;
 if result.control_stdin&&result.command!="serve-node"{return Err("--control-stdin requires serve-node".into());}
 if result.batch&&result.command!="eval"{return Err("--batch requires eval".into());}
 if grace_set&&!matches!(result.command.as_str(),"run"|"run-project"|"eval"|"serve-node"){return Err("--grace-ms applies to run, run-project, eval or serve-node".into());}
 result.runtime.process=cel_nested_vm::process::Context::new(startup,std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)))?;
 result.runtime.handle_signals=matches!(result.command.as_str(),"run"|"run-project"|"eval"|"serve-node");
 if result.upgrade_spawn&&(result.command!="serve-node"||result.upgrade.as_ref().is_none_or(|upgrade|upgrade.allow.first().is_none_or(|entry|!result.spawn.allow.contains(entry)))){return Err("--upgrade-spawn requires serve-node, complete upgrade options and an installed allowed entry".into());}
 if schema_set&&!matches!(result.command.as_str(),"run"|"serve"|"serve-node"){return Err("--schema-version requires run, serve or serve-node".into());}
 result.runtime.schema_version=result.schema_version;
 if let Some(upgrade)=&result.upgrade{
  let can_upgrade=matches!(result.command.as_str(),"serve"|"serve-node")||(result.command=="run"&&result.runtime.service.is_some());
  if !can_upgrade{return Err("upgrade options require serve, serve-node or run --service".into());}
  upgrade.validate().map_err(|errors|errors[0].message.clone())?;
 }
 if spawn_requested{
  if result.command!="serve-node"{return Err("spawn package options require serve-node".into());}
  result.spawn.validate().map_err(|errors|errors[0].message.clone())?;
 }
 if result.module_root.is_some()&&result.command!="shell"{return Err("--module-root is only available with shell".into());}
 if result.command=="shell"&&(actor.is_some()||handler.is_some()||!call_args.is_empty()||!result.request_checks.is_empty()||
    args.iter().any(|arg|matches!(arg.as_str(),"--mailbox-capacity"))){
  return Err("shell infers suspension automatically; Actor and I/O options require run or serve".into());
 }
 if let Some(name)=node_name{
  if result.command=="run-project"{return Err("node options require shell, run, eval --program, serve or serve-node".into());}
  let shell=result.command=="shell";
  let peer=if shell{peer.unwrap_or_default()}else{peer.ok_or("--node requires --connect PEER or --accept PEER")?};
  let config=cel_distributed::rpc_node::Config{name,peer,accept:accepting,
   discovery:discovery.as_deref().unwrap_or("127.0.0.1:45369").parse().map_err(|_|"invalid discovery IP:PORT")?,
   local_dev,cookie_env,setup_timeout:Duration::from_millis(node_timeout.unwrap_or(30_000)),
   listen:node_listen.as_deref().unwrap_or("127.0.0.1:0").parse().map_err(|_|"invalid node listen IP:PORT")?,
   advertise:node_advertise.as_deref().map(str::parse).transpose().map_err(|_|"invalid node advertise IP:PORT")?,
   peer_discovery:peer_discovery.as_deref().map(str::parse).transpose().map_err(|_|"invalid peer discovery IP:PORT")?,
   liveness:cel_distributed::rpc::LivenessConfig{interval:Duration::from_millis(heartbeat.unwrap_or(5000)),timeout:Duration::from_millis(node_dead.unwrap_or(20000))},
   discovery_recovery:cel_distributed::rpc_node::DiscoveryRecovery{initial:Duration::from_millis(reg_retry.unwrap_or(100)),maximum:Duration::from_millis(reg_retry_max.unwrap_or(5000))},
   reconnect:cel_distributed::rpc_node::ReconnectConfig{enabled:!no_reconnect,initial:Duration::from_millis(reconnect.unwrap_or(100)),maximum:Duration::from_millis(reconnect_max.unwrap_or(5000)),attempt_timeout:Duration::from_millis(reconnect_attempt.unwrap_or(500))},
   credit:cel_distributed::rpc::CreditConfig{frames:credit_frames.unwrap_or(64),bytes:credit_bytes.unwrap_or(4*1024*1024)},
   batch:cel_distributed::rpc::BatchConfig{messages:usize::try_from(batch_messages.unwrap_or(8)).map_err(|_|"batch count is too large")?,bytes:usize::try_from(batch_bytes.unwrap_or(1024*1024)).map_err(|_|"batch bytes are too large")?}};
  if shell{config.validate_shell()?;}else{config.validate()?;}
  result.runtime.node=Some(config);
 }else if peer.is_some()||discovery.is_some()||cookie_env.is_some()||local_dev||node_timeout.is_some()||node_listen.is_some()||node_advertise.is_some()||peer_discovery.is_some()||heartbeat.is_some()||node_dead.is_some()||reg_retry.is_some()||reg_retry_max.is_some()||no_reconnect||reconnect.is_some()||reconnect_max.is_some()||reconnect_attempt.is_some()||credit_frames.is_some()||credit_bytes.is_some()||batch_messages.is_some()||batch_bytes.is_some(){return Err("node options require --node NAME".into());}
 if result.command=="serve-node"{
  if result.runtime.node.is_none()||result.export.is_none()||result.export_handlers.is_empty(){return Err("serve-node requires --node, --export NAME and explicit --export-handler selections".into());}
  let export=result.export.as_ref().unwrap();if export.is_empty()||export.chars().any(char::is_control){return Err("invalid export name".into());}
 }else if result.export.is_some()||!result.export_handlers.is_empty()||result.max_requests.is_some(){return Err("export options and --max-requests require serve-node".into());}
 if result.upgrade.is_some()&&result.command=="serve"&&result.runtime.node.is_some(){return Err("node-attached publication requires serve-node".into());}
 if result.upgrade.is_some()&&result.command=="run"&&result.runtime.node.is_some(){return Err("node-connected service publication requires coordinated serve-node exports; local service watch cannot publish node contracts".into());}
 if matches!(result.command.as_str(),"serve"|"serve-node"){
  if handler.is_some()||!call_args.is_empty(){return Err("serve selects an Actor; each input line selects a Handler and its constants".into());}
  result.serve_actor=Some(actor.ok_or("serve requires --actor NAME")?);result.json=true;
  if !result.request_checks.is_empty()&&!result.runtime.check_only{return Err("--request is only available with serve --check".into());}
 }else if actor.is_some()||handler.is_some()||!call_args.is_empty(){
  result.runtime.actor=Some(ActorEntry{actor:actor.ok_or("--handler/--arg requires --actor")?,
   handler:handler.ok_or("--actor requires --handler")?,arguments:call_args});
 }
 if !result.request_checks.is_empty()&&result.command!="serve"{return Err("request checks require serve".into());}
 if result.runtime.async_snippet&&(result.command!="eval"||result.program||result.runtime.actor.is_some()){
  return Err("--async requires eval snippet mode".into());
 }
 if result.runtime.actor.is_some()&&(result.command=="run-project"||result.command=="eval"&&!result.program){
  return Err("Actor selection requires run or eval --program; start project Actors from async main".into());
 }
 if io_root.is_some()&&!allow_io{return Err("--io-root cannot be combined with --no-io".into());}
 if result.runtime.max_actors==0{return Err("--max-actors must be >=1".into());}
 if allow_io{result.runtime.io=Some(cel_nested_vm::std_io::Config{environment:exposed_env,stdin_enabled:matches!(result.command.as_str(),"run"|"run-project"|"eval"),root:io_root.unwrap_or_else(||".".into()),allowed_ports,max_ports,..Default::default()});}
 if result.command=="run"&&result.runtime.service.is_some(){result.runtime.service_update=result.upgrade.clone();}
 Ok(result)
}
fn read_source_bytes(input:impl Read)->std::result::Result<Vec<u8>,String>{
 let mut bytes=Vec::new();
 input.take((MAX_SOURCE_BYTES+1) as u64).read_to_end(&mut bytes).map_err(|error|error.to_string())?;
 Ok(bytes)
}
fn source_text(bytes:Vec<u8>)->std::result::Result<String,String>{
 if bytes.len()>MAX_SOURCE_BYTES{return Err("dynamic source exceeds source size limit".into());}
 String::from_utf8(bytes).map_err(|_|"source must be UTF-8".into())
}
fn read_source(input:impl Read)->std::result::Result<String,String>{
 source_text(read_source_bytes(input)?)
}
// None denotes a package. Read ordinary source once and reuse the bytes
// probed for package magic, including for files with uncommon extensions.
fn read_program_file(path:&Path)->std::result::Result<Option<String>,String>{
 if build_cli::has_package_extension(path){return Ok(None);}
 let file=std::fs::File::open(path).map_err(|error|error.to_string())?;
 let bytes=read_source_bytes(file)?;
 let is_package=celc_project::bundle::is_package_bytes;
 if is_package(&bytes){return Ok(None);}
 // A long shebang can put the magic outside the source-sized prefix.
 if bytes.len()>MAX_SOURCE_BYTES && bytes.starts_with(b"#!")
  && bytes.iter().position(|&byte|byte==b'\n').is_none_or(|newline|newline+5>bytes.len())
  && std::fs::read(path).is_ok_and(|bytes|is_package(&bytes)){
  return Ok(None);
 }
 source_text(bytes).map(Some)
}
/// Dispatch a recognized direct-execution command and return its process
/// status. All diagnostics, including invalid options, use JSON when asked.
pub fn run(args:&[String])->i32{
 if args.first().map(String::as_str)!=Some("crash-dump")&&!(args.len()==2&&args[1]=="--help"){
  crate::crash_dump::install_panic_dump_hook(Some(crate::crash_dump::DEFAULT_CRASH_DUMP_PATH));
 }
 if let Some(cmd)=args.first(){
  if cmd=="publish"{return publish::run(&args[1..]);}
  if cmd=="release"||cmd=="upgrade"{return upgrade_cli::run(&args[1..]);}
  if cmd=="doc"{return doc_cli::run(&args[1..]);}
  if cmd=="test"{return test_cli::run(&args[1..]);}
  if cmd=="fmt"{return fmt_cli::run(&args[1..]);}
  if cmd=="fix"{return fix_cli::run(&args[1..]);}
  if cmd=="grammar"{return grammar_cli::run(&args[1..]);}
  if cmd=="watch"{return watch_cli::run(&args[1..]);}
  if cmd=="lsp"{return lsp_cli::run(&args[1..]);}
  if cmd=="crash-dump"{return crate::crash_dump::run_cli(&args[1..]);}
  if build_cli::recognizes(cmd){return build_cli::run(cmd,&args[1..]);}
 }
 if args.len()==2&&args[1]=="--help"{println!("{USAGE}");return 0;}
 let json_requested=args.first().is_some_and(|command|matches!(command.as_str(),"serve"|"serve-node"))||args.iter().take_while(|arg|arg.as_str()!="--").any(|arg|arg=="--json"||arg=="--batch");
 let parsed=match arguments(args){
  Ok(parsed)=>parsed,Err(error)=>{
   return render(Err(vec![Diagnostic::new("arguments","E_ARGUMENTS",error)]),json_requested);
  }
 };
 let _sched_guard=celc_mir::atom::enter_scheduler_count(parsed.runtime.schedulers);
 if let Some(limit)=parsed.max_atoms{
  if let Err(error)=celc_mir::atom::configure_limit(limit){
   return render(Err(vec![Diagnostic::new("arguments","E_ATOM_LIMIT",error.to_string())]),json_requested);
  }
 }
 if parsed.command=="serve"{return resident::run(parsed);}
 if parsed.command=="serve-node"{return node::run(parsed);}
 if parsed.command=="shell"{return shell::run(parsed);}
 if parsed.command=="eval"&&parsed.batch{return run_eval_batch(parsed);}
 let evaluation=if parsed.command=="run-project"{
  crate::evaluate_project_with_runtime(Path::new(&parsed.input[0]),&parsed.input[1],parsed.options,parsed.runtime)
 }else if parsed.command=="run"&&parsed.input[0]!="-"{
  let path=Path::new(&parsed.input[0]);
  match read_program_file(path){
   Ok(None)=>crate::evaluate_package_with_runtime(path,parsed.options,parsed.runtime),
   Ok(Some(source))=>crate::evaluate_source(&source,celc_parser::source_file_name(path),
    Mode::Program,parsed.options,parsed.runtime),
   Err(error)=>Err(vec![Diagnostic::new("input","E_INPUT",error)]),
  }
 }else{
  let from_stdin=parsed.stdin||parsed.command=="run";
  let source=if from_stdin{
   read_source(io::stdin().lock())
  }else{Ok(parsed.input[0].clone())};
  source.map_err(|error|vec![Diagnostic::new("input","E_INPUT",error)]).and_then(|source|{
   let mode=if parsed.command=="run"||parsed.program{Mode::Program}else{Mode::Snippet};
   let file=if from_stdin{"<stdin>"}else{"<eval>"};
   crate::evaluate_source(&source,file,mode,parsed.options,parsed.runtime)
  })
 };
 render(evaluation,parsed.json)
}
fn run_eval_batch(parsed:Arguments)->i32{
 use std::io::BufRead;
 let stdin=io::stdin();
 let mut stdout=io::stdout().lock();
 let mut reader=io::BufReader::new(stdin.lock());
 let mut line=String::new();
 loop{
  line.clear();
  match reader.read_line(&mut line){
   Ok(0)=>return 0,
   Ok(_)=>{},
   Err(_)=>return 1,
  }
  let trimmed=line.trim();
  if trimmed.is_empty(){continue;}
  let evaluation=match serde_json::from_str::<serde_json::Value>(trimmed){
   Ok(serde_json::Value::Object(map))=>{
    let mode=match map.get("mode").and_then(serde_json::Value::as_str){
     Some("program")=>Ok(Mode::Program),
     Some("snippet")=>Ok(Mode::Snippet),
     _=>Err(vec![Diagnostic::new("input","E_INPUT","batch request requires mode 'program' or 'snippet'")]),
    };
    let source=match map.get("source").and_then(serde_json::Value::as_str){
     Some(s) if s.len()<=MAX_SOURCE_BYTES=>Ok(s),
     Some(_)=>Err(vec![Diagnostic::new("input","E_SOURCE_LIMIT","dynamic source exceeds source size limit")]),
     None=>Err(vec![Diagnostic::new("input","E_INPUT","batch request requires string 'source'")]),
    };
    match (mode,source){
     (Ok(mode),Ok(source))=>{
      let mut options=parsed.options.clone();
      options.deadline=parsed.timeout_ms.and_then(|ms|Instant::now().checked_add(Duration::from_millis(ms)));
      let mut runtime=parsed.runtime.clone();
      runtime.handle_signals=false;
      if let Ok(proc_ctx)=cel_nested_vm::process::Context::new(Vec::new(),std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))){
       runtime.process=proc_ctx;
      }
      crate::evaluate_source(source,"<stdin>",mode,options,runtime)
     }
     (Err(e),_)|(_,Err(e))=>Err(e),
    }
   }
   _=>Err(vec![Diagnostic::new("input","E_INPUT","batch request must be a JSON object")]),
  };
  let encoded=match encode_report(&evaluation){
   Ok(encoded)=>encoded,
   Err(())=>String::from(
    "{\"ok\":false,\"exitCode\":1,\"result\":null,\"stdout\":\"\",\"diagnostics\":[{\"stage\":\"output\",\"code\":\"E_JSON_LIMIT\",\"message\":\"structured result exceeds output capacity\"}],\"checkedOnly\":false,\"resultType\":null,\"stats\":null}"),
  };
  if writeln!(stdout,"{encoded}").is_err()||stdout.flush().is_err(){return 1;}
 }
}
fn render(result:std::result::Result<Execution,Vec<Diagnostic>>,json:bool)->i32{
 let status=match &result{Ok(execution) if execution.outcome.error.is_none()=>0,_=>1};
 if json{
  let (encoded,rendered_status)=match encode_report(&result){
   Ok(encoded)=>(encoded,status),Err(())=>(String::from(
    "{\"ok\":false,\"exitCode\":1,\"result\":null,\"stdout\":\"\",\"diagnostics\":[{\"stage\":\"output\",\"code\":\"E_JSON_LIMIT\",\"message\":\"structured result exceeds output capacity\"}],\"checkedOnly\":false,\"resultType\":null,\"stats\":null}"),1),
  };
  if writeln!(io::stdout().lock(),"{encoded}").is_err(){return 1;}
  return rendered_status;
 }
 match result{
  Ok(execution)=>{
   if execution.checked_only{
    println!("checked: {}",result_type_name(execution.result_type.as_ref()));return status;
   }
   if io::stdout().lock().write_all(&execution.outcome.output).is_err(){return 1;}
   if let Some(error)=execution.outcome.error{eprintln!("{}: {error}",error.code());}
   else if let (Some(shape),Some(value))=(execution.result_type,execution.outcome.reply){
    match &value{
     Value::I64(number)=>println!("{number}"),Value::U64(number)=>println!("{number}"),
     Value::Float(number)=>println!("{number}"),
     Value::Wide(number)=>println!("{number}"),
     Value::Bool(value)=>println!("{value}"),
     _=>{
      let mut writer=Json::new();
      if writer.value(&shape,&value).is_err(){eprintln!("E_JSON_LIMIT: result exceeds display limit");return 1;}
      println!("{}",writer.text);
     },
    }
   }
  },
  Err(errors)=>for error in errors{
   if let Some(location)=error.location{
    if error.severity.is_error(){eprintln!("{}:{}: {}: {}",location.line,location.column,error.code,error.message);}
    else{eprintln!("{}:{}: {}: {}: {}",location.line,location.column,error.severity.as_str(),error.code,error.message);}
   }else if error.severity.is_error(){eprintln!("{}: {}",error.code,error.message);}
   else{eprintln!("{}: {}: {}",error.severity.as_str(),error.code,error.message);}
  },
 }
 status
}
pub(crate) fn quote_json(value:&str)->std::result::Result<String,()>{let mut json=Json::new();json.string(value)?;Ok(json.text)}
pub(crate) fn json_result(shape:&ValueShape,value:&Value)->std::result::Result<String,String>{
 let mut json=Json::new();
 json.value(shape,value).map_err(|_|"cannot encode dynamic call result".to_string())?;
 Ok(json.text)
}
pub(crate) fn shell_value_text(shape: &ValueShape, raw: &ValueShape, value: &Value, limit: usize) -> std::result::Result<String, ()> {
 let mut writer = Json { text: String::new(), limit };
 shell::display_value(&mut writer, shape, raw, value)?;
 Ok(writer.text)
}
struct Json{text:String,limit:usize}
impl Json{
 fn new()->Self{Self{text:String::new(),limit:usize::MAX}}
 fn raw(&mut self,value:&str)->std::result::Result<(),()>{
  if value.len()>self.limit.saturating_sub(self.text.len()){return Err(());}
  self.text.push_str(value);Ok(())
 }
 fn string(&mut self,value:&str)->std::result::Result<(),()>{
  self.raw("\"")?;
  for character in value.chars(){
   match character{
    '"'=>self.raw("\\\"")?,'\\'=>self.raw("\\\\")?,'\n'=>self.raw("\\n")?,
    '\r'=>self.raw("\\r")?,'\t'=>self.raw("\\t")?,
    c if (c as u32)<32=>self.raw(&format!("\\u{:04x}",c as u32))?,
    c=>{let mut bytes=[0;4];self.raw(c.encode_utf8(&mut bytes))?;},
   }
  }
  self.raw("\"")
 }
 fn value(&mut self,shape:&ValueShape,value:&Value)->std::result::Result<(),()>{
  match (shape,value){
   (ValueShape::I64|ValueShape::Narrow(_),Value::I64(number))=>self.string(&number.to_string()),
   (ValueShape::U64|ValueShape::Narrow(_),Value::U64(number))=>self.string(&number.to_string()),
   (ValueShape::Wide(kind),Value::Wide(number)) if *kind==number.kind()=>self.string(&number.to_string()),
   (ValueShape::Char,Value::Char(character))=>self.string(&character.to_string()),
   (ValueShape::Float(kind),Value::Float(number)) if *kind==number.kind()=>{
    let text=number.to_string();
    if number.is_finite(){self.raw(&text)}else{self.string(&text)}
   },
   (ValueShape::Bool,Value::Bool(value))=>self.raw(if *value{"true"}else{"false"}),
   (ValueShape::HeapText|ValueShape::Text,Value::Text(text))=>self.string(text),
   (ValueShape::Atom,Value::Atom(name))=>{
    self.raw("{\"atom\":")?;self.string(name)?;self.raw("}")
   },
   (ValueShape::Binary,Value::Bytes(bytes))=>{
    self.raw("{\"encoding\":\"hex\",\"data\":\"")?;
    for byte in bytes{self.raw(&format!("{byte:02x}"))?;}self.raw("\"}")
   },
   (ValueShape::Binary,Value::Owned(handle))=>{
    let bytes=celc_mir::heap_codec::materialize_heap_bytes(handle.raw()).map_err(|_|())?;
    self.raw("{\"encoding\":\"hex\",\"data\":\"")?;
    for byte in &bytes{self.raw(&format!("{byte:02x}"))?;}self.raw("\"}")
   },
   (ValueShape::Array(element,_)|ValueShape::Slice(element)|ValueShape::Vector(element),
    Value::Array(values)|Value::Slice(values))=>{
    self.raw("[")?;for (index,value) in values.iter().enumerate(){
     if index!=0{self.raw(",")?;}self.value(element,value)?;
    }self.raw("]")
   },
   (ValueShape::Vector(element), Value::Vector{elements:values,..})=>{
    self.raw("[")?;for (index,value) in values.iter().enumerate(){
     if index!=0{self.raw(",")?;}self.value(element,value)?;
    }self.raw("]")
   },
   (ValueShape::Map(_),Value::Map(entries))=>{
    let (key,value)=shape.map_parts().map_err(|_|())?;
    self.raw("[")?;for (index,(entry_key,entry_value)) in entries.iter().enumerate(){
     if index!=0{self.raw(",")?;}self.raw("{\"key\":")?;self.value(key,entry_key)?;
     self.raw(",\"value\":")?;self.value(value,entry_value)?;self.raw("}")?;
    }self.raw("]")
   },
   // An `Owned<T>` handle is process-local. Render its logical payload by
   // walking the live value tree instead of leaking the raw integer.
   (ValueShape::Struct{name,..},Value::Record(values))
    if name.starts_with(celc_mir::owned_boundary::CARRIER_PREFIX)
    && matches!(values.as_slice(),[Value::Owned(_)|Value::U64(_)])=>{
    let handle=match values.as_slice(){
     [Value::Owned(h)]=>h.raw(),
     [Value::U64(h)]=>*h,
     _=>return Err(()),
    };
    let (payload,logical)=celc_mir::owned_boundary::logical_cell(handle).map_err(|_|())?;
    self.raw("{\"Owned\":")?;self.value(&payload,&logical)?;self.raw("}")
   },
   (ValueShape::Struct{name,..},Value::Record(values)) if celc_actor::local_actor::reference_info(name).is_some()=>{
    let (kind,actor)=celc_actor::local_actor::reference_info(name).unwrap();
    if kind=="Ref"{
     let [Value::U64(high),Value::U64(low),Value::U64(serial)]=values.as_slice() else{return Err(());};
     self.raw("{\"kind\":\"Ref\",\"id\":")?;self.string(&format!("{high:016x}{low:016x}:{serial:016x}"))?;return self.raw("}");
    }
    let [Value::U64(_),Value::U64(slot)]=values.as_slice() else{return Err(());};
    if actor.is_empty(){self.raw("{\"kind\":")?;self.string(kind)?;self.raw(",\"id\":")?;self.string(&slot.to_string())?;return self.raw("}");}
    self.raw("{\"actor\":")?;self.string(actor)?;self.raw(",\"id\":")?;self.string(&slot.to_string())?;
    if kind!="ActorRef"{self.raw(",\"kind\":")?;self.string(kind)?;}self.raw("}")
   },
   (ValueShape::Struct{name,..},value) if name=="Json"=>self.raw(&celc_mir::codecs::json_text(value).map_err(|_|())?),
   (ValueShape::Struct{fields,..},Value::Record(values)) if shape.is_tuple()=>{
    self.raw("[")?;for (index,((_,shape),value)) in fields.iter().zip(values).enumerate(){
     if index!=0{self.raw(",")?;}self.value(shape,value)?;
    }self.raw("]")
   },
   (ValueShape::Struct{fields,..},Value::Record(values))=>{
    self.raw("{")?;for (index,((name,shape),value)) in fields.iter().zip(values).enumerate(){
     if index!=0{self.raw(",")?;}self.string(name)?;self.raw(":")?;self.value(shape,value)?;
    }self.raw("}")
   },
   (ValueShape::Option(_),Value::None)=>self.raw("{\"variant\":\"None\"}"),
   (ValueShape::Option(inner),Value::Some(value))=>self.variant("Some",Some((inner,value))),
   (ValueShape::Result(ok,_),Value::Ok(value))=>self.variant("Ok",Some((ok,value))),
   (ValueShape::Result(_,error),Value::Err(value))=>self.variant("Err",Some((error,value))),
   (ValueShape::Enum{name,..},Value::Variant{..})if name.starts_with("Fn<")||name.starts_with("__cel_callable_")&&!name.ends_with("_env")=>self.string("<function>"),
   (ValueShape::Enum{variants,..},Value::Variant{tag,payload})=>{
    let (name,shape)=variants.get(*tag as usize).ok_or(())?;
    self.variant(name,shape.as_ref().zip(payload.as_deref()))
   },
   _=>Err(()),
  }
 }
 fn variant(&mut self,name:&str,payload:Option<(&ValueShape,&Value)>)->std::result::Result<(),()>{
  self.raw("{\"variant\":")?;self.string(name)?;
  if let Some((shape,value))=payload{self.raw(",\"value\":")?;self.value(shape,value)?;}
  self.raw("}")
 }
}
fn type_name(shape:&ValueShape)->String{
 match shape{
  ValueShape::I64=>"i64".into(),ValueShape::U64=>"u64".into(),ValueShape::Bool=>"bool".into(),
  ValueShape::Narrow(kind)=>kind.name().into(),
  ValueShape::Float(kind)=>kind.name().into(),
  ValueShape::Wide(kind)=>kind.name().into(),
  ValueShape::Char=>"char".into(),
  ValueShape::HeapText|ValueShape::Text=>"String".into(),ValueShape::Atom=>"atom".into(),ValueShape::Binary=>"Binary".into(),
  ValueShape::Vector(element)=>format!("Vec<{}>",type_name(element)),
  ValueShape::Array(element,length)=>format!("Array<{};{length}>",type_name(element)),
  ValueShape::Slice(element)=>format!("Slice<{}>",type_name(element)),
  ValueShape::Option(element)=>format!("Option<{}>",type_name(element)),
  ValueShape::Result(ok,error)=>format!("Result<{},{}>",type_name(ok),type_name(error)),
  ValueShape::Struct{fields,..} if shape.is_tuple()=>format!("{{{}}}",fields.iter().map(|(_,shape)|type_name(shape)).collect::<Vec<_>>().join(", ")),
  ValueShape::Struct{name,..}|ValueShape::Enum{name,..}=>celc_actor::local_actor::reference_info(name).map(|(kind,actor)|if actor.is_empty(){kind.into()}else{format!("{kind}<{actor}>")}).unwrap_or_else(||name.clone()),
  ValueShape::Map(_)=>shape.map_parts().map(|(key,value)|format!("Map<{},{}>",type_name(key),type_name(value)))
   .unwrap_or_else(|_|"<invalid>".into()),
 }
}
fn result_type_name(shape:Option<&ValueShape>)->String{
 shape.map_or_else(||celc_parser::VOID_TYPE.into(),type_name)
}
fn diagnostic(writer:&mut Json,error:&Diagnostic)->std::result::Result<(),()>{
 writer.raw("{\"stage\":")?;writer.string(error.stage)?;writer.raw(",\"severity\":")?;
 writer.string(error.severity.as_str())?;writer.raw(",\"code\":")?;
 writer.string(&error.code)?;writer.raw(",\"message\":")?;writer.string(&error.message)?;
 writer.raw(",\"location\":")?;
 if let Some(location)=&error.location{
  writer.raw(&format!("{{\"start\":{},\"end\":{},\"line\":{},\"column\":{}}}",
   location.start,location.end,location.line,location.column))?;
 }else{writer.raw("null")?;}writer.raw("}")
}
fn encode_report(result:&std::result::Result<Execution,Vec<Diagnostic>>)->std::result::Result<String,()>{
 let mut writer=Json::new();
 let (success,output)=match result{
  Ok(execution)=>(execution.outcome.error.is_none(),execution.outcome.output.as_slice()),
  Err(_)=>(false,&[][..]),
 };
 writer.raw(if success{"{\"ok\":true,\"exitCode\":0,\"result\":"}else{"{\"ok\":false,\"exitCode\":1,\"result\":"})?;
 if let Ok(execution)=result{
  if execution.checked_only{writer.raw("null")?;}
  else if success{
   if let (Some(shape),Some(value))=(&execution.result_type,&execution.outcome.reply){
    writer.raw("{\"type\":")?;writer.string(&type_name(shape))?;writer.raw(",\"value\":")?;
    writer.value(shape,value)?;writer.raw("}")?;
   }else{
    writer.raw("{\"type\":")?;writer.string(celc_parser::VOID_TYPE)?;writer.raw(",\"value\":null}")?;
   }
  }else{writer.raw("null")?;}
 }else{writer.raw("null")?;}
 writer.raw(",\"stdout\":")?;writer.string(std::str::from_utf8(output).map_err(|_|())?)?;
 writer.raw(",\"diagnostics\":[")?;
 match result{
  Err(errors)=>for (index,error) in errors.iter().enumerate(){
   if index!=0{writer.raw(",")?;}diagnostic(&mut writer,error)?;
  },
  Ok(execution)=>if let Some(error)=&execution.outcome.error{
   diagnostic(&mut writer,&Diagnostic::new("runtime",error.code(),error.to_string()))?;
  },
 }
 writer.raw("],\"checkedOnly\":")?;
 writer.raw(if result.as_ref().is_ok_and(|execution|execution.checked_only){"true"}else{"false"})?;
 writer.raw(",\"resultType\":")?;
 if let Ok(execution)=result{writer.string(&result_type_name(execution.result_type.as_ref()))?;}else{writer.raw("null")?;}
 writer.raw(",\"stats\":")?;
 if let Ok(execution)=result{
  if execution.checked_only{writer.raw("null")?;writer.raw("}")?;return Ok(writer.text);}
  let stats=&execution.outcome.stats;
  // Only the experimental whole-function LLVM benchmark lacks accounting.
  let accounted=if stats.jit_unaccounted{",\"accounted\":false"}else{""};
  let suppress_obs=std::env::var("CEL_BACKEND_OBSERVABILITY").ok().is_some_and(|v|matches!(v.trim().to_ascii_lowercase().as_str(),"0"|"off"|"false"|"no"));
  let obs=if suppress_obs{
   String::new()
  }else{
   let backend=if stats.backend.is_empty(){"none"}else{stats.backend};
   let frames=if stats.jit_frames.is_empty(){String::new()}else{format!(",\"jitFrames\":\"{}\"",stats.jit_frames)};
   format!(",\"backend\":\"{backend}\",\"metered\":{}{frames}",!stats.jit_unaccounted)
  };
  writer.raw(&format!("{{\"fuelUsed\":{},\"steps\":{},\"maxDepth\":{},\"peakLogicalMemoryBytes\":{}{obs}{accounted}}}",
   stats.fuel_used,stats.steps,stats.max_depth,stats.peak_memory_bytes))?;
 }else{writer.raw("null")?;}
 writer.raw("}")?;Ok(writer.text)
}

#[cfg(test)]
mod stats_report_tests{
 use super::*;
 /// A caller reading the JSON report must be able to tell a real zero-fuel
 /// measurement from a JIT kernel that never accounted anything, and see the
 /// execution backend by default without setting an env flag.
 #[test]
 fn unaccounted_jit_stats_are_labelled_in_json(){
  let source="main():u64 -> return 7.";
  let plain=encode_report(&crate::evaluate(source,Mode::Program,Options::default())).unwrap();
  let mut jitted=crate::evaluate(source,Mode::Program,Options::default()).unwrap();
  // Flip only the marker: the rest of the report must stay identical.
  jitted.outcome.stats.jit_unaccounted=true;
  let marked=encode_report(&Ok(jitted)).unwrap();
  assert!(plain.contains("\"backend\":"),"{plain}");
  assert!(plain.contains("\"metered\":true"),"{plain}");
  assert!(!plain.contains("accounted"),"{plain}");
  assert!(marked.contains(",\"accounted\":false}"),"{marked}");
  assert!(marked.contains("\"metered\":false"),"{marked}");
  assert_eq!(
   marked.replace(",\"accounted\":false","").replace("\"metered\":false","\"metered\":true"),
   plain,
   "the interpreter report changed"
  );
 }

 #[test]
 fn json_diagnostics_include_severity(){
  let err_report=encode_report(&Err(vec![
   Diagnostic::new("type","E_TYPE","type mismatch"),
   Diagnostic::warning("syntax","W_DEPRECATED","legacy syntax"),
  ])).unwrap();
  assert!(err_report.contains("\"severity\":\"error\""),"{err_report}");
  assert!(err_report.contains("\"severity\":\"warning\""),"{err_report}");
 }
}

#[cfg(test)]
mod atom_limit_option_tests{
 use super::*;
 #[test]
 fn service_atom_count_option_is_parsed_before_runtime_start(){
  let args=["serve","main.cer","--actor","Worker","--max-atoms","5000000"].map(str::to_owned);
  assert_eq!(arguments(&args).ok().unwrap().max_atoms,Some(5_000_000));
  for invalid in ["0","-1","invalid"]{
   let args=["serve","main.cer","--actor","Worker","--max-atoms",invalid].map(str::to_owned);
   assert!(arguments(&args).is_err());
  }
 }
}

#[cfg(test)]
mod io_option_tests{
 use super::*;
 #[test]
 fn cli_enables_io_by_default_and_allows_shell_io_root_and_no_io(){
  let run_default=["run","main.cer"].map(str::to_owned);
  assert!(arguments(&run_default).ok().unwrap().runtime.io.is_some());

  let shell_default=["shell"].map(str::to_owned);
  assert!(arguments(&shell_default).ok().unwrap().runtime.io.is_some());

  let shell_root=["shell","--io-root","/tmp"].map(str::to_owned);
  assert_eq!(arguments(&shell_root).ok().unwrap().runtime.io.unwrap().root,std::path::PathBuf::from("/tmp"));

  let no_io=["run","main.cer","--no-io"].map(str::to_owned);
  assert!(arguments(&no_io).ok().unwrap().runtime.io.is_none());

  let shell_no_io=["shell","--no-io"].map(str::to_owned);
  assert!(arguments(&shell_no_io).ok().unwrap().runtime.io.is_none());

  let compat=["run","main.cer","--allow-io"].map(str::to_owned);
  assert!(arguments(&compat).ok().unwrap().runtime.io.is_some());

  let conflict=["run","main.cer","--no-io","--io-root","/tmp"].map(str::to_owned);
  assert!(arguments(&conflict).is_err());
  assert_eq!(arguments(&run_default).ok().unwrap().runtime.max_actors,1_048_576);
  assert_eq!(arguments(&shell_default).ok().unwrap().runtime.max_actors,1_048_576);
  let shell_actors=["shell","--max-actors","50000"].map(str::to_owned);
  assert_eq!(arguments(&shell_actors).ok().unwrap().runtime.max_actors,50_000);
 }
}

/// Execute a `CELX1` self-contained standalone binary directly (`cel bundle-exe` output).
/// All CLI toolchain subcommands and relative `<exe_dir>/lib/*/cbin` scans are locked out.
pub fn run_standalone_celx1(
 embedded: celc_project::bundle::EmbeddedCelx1,
 app_args: Vec<String>,
) -> i32 {
 crate::crash_dump::install_panic_dump_hook(Some(crate::crash_dump::DEFAULT_CRASH_DUMP_PATH));
 let mut runtime = Runtime {
  handle_signals: true,
  ..Default::default()
 };
 if (embedded.flags & celc_project::bundle::CELX1_FLAG_SERVICE) != 0 {
  runtime.service = Some(Default::default());
 }
 if (embedded.flags & celc_project::bundle::CELX1_FLAG_NO_IO) == 0 {
  runtime.io = Some(cel_nested_vm::std_io::Config {
   stdin_enabled: true,
   root: ".".into(),
   ..Default::default()
  });
 }
 match cel_nested_vm::process::Context::new(
  app_args,
  std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
 ) {
  Ok(ctx) => runtime.process = ctx,
  Err(e) => {
   return render(
    Err(vec![Diagnostic::new("arguments", "E_ARGUMENTS", e)]),
    false,
   );
  }
 }
 let evaluation = crate::evaluate_loaded_package_with_runtime(
  embedded.package,
  Options::default(),
  runtime,
 );
 render(evaluation, false)
}
