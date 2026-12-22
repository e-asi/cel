//! Serial, bounded async submissions for the Shell.
//!
//! Each verified segment uses metered Cranelift code and its
//! independent retained-value table. Async calls use an explicit parent stack;
//! timers and explicitly admitted private Shared cells are driven externally.
//! The default constructor has no Actor or I/O capabilities; the Shell owns
//! persistent cell Actors and collects resources after each settled submission.
//! All input/carry values are moved between segments, never deep-cloned by this
//! driver. Compiled frames budget their own copies, and the driver accounts for
//! the inputs and suspended parents that remain alive alongside that work.
use std::collections::BTreeMap;
use std::mem::size_of;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use celc_async_mir::{builtins, session};
use celc_mir::sum_layout::{Value, ValueShape};
use crate::eval::{Error, Options, Outcome, SessionOutcome, SessionProgram, Stats};

struct Segment { program: SessionProgram, exit: session::Exit, parameters:usize }
struct Function { segments: Vec<Segment> }

/// Immutable executable graph. Construction verifies the entire graph before
/// any user code runs or any timer is started.
pub struct Program { entry: String, functions: BTreeMap<String, Function>, effects:BTreeMap<String,EffectSignature> }

#[derive(Clone,Debug,PartialEq,Eq)]
pub struct EffectSignature { pub arguments:Vec<ValueShape>, pub result:Option<ValueShape> }
pub struct EffectResult { pub reply:Option<Value>, pub stats:Stats,pub error:Option<Error> }
/// Only effects admitted by the immutable graph's exact signature table can
/// reach this host. The ordinary constructor has no external capabilities.
pub trait Effects {
    fn invoke(&mut self,name:&str,arguments:Vec<Value>,options:Options)->Result<EffectResult,Error>;
    fn retained_bytes(&self)->Result<usize,Error>{Ok(0)}
}

impl Program {
    pub fn new(plan: session::Program) -> Result<Self, Error> {
        Self::new_with_effects(plan,BTreeMap::new())
    }
    pub fn new_with_effects(plan:session::Program,effects:BTreeMap<String,EffectSignature>)->Result<Self,Error>{
        plan.verify().map_err(|error| Error::InvalidPlan(error.0))?;
        if effects.keys().any(|name|!celc_async_mir::shared::external(name)){
            return Err(Error::InvalidPlan("Shell external driver is restricted to Shared cells".into()));
        }
        for (name, function) in &plan.functions {
            if builtins::is_builtin(name) || builtins::is_local_actor(name) {
                return Err(Error::InvalidPlan("async Shell functions cannot replace effect drivers".into()));
            }
            for segment in &function.segments {
                if let session::Exit::Await { callee, arguments, result, bind_result, .. } = &segment.exit {
                    if callee == builtins::SLEEP_MS {
                        if arguments != &[ValueShape::U64] || result.is_some() || *bind_result {
                            return Err(Error::InvalidPlan("async Shell timer signature must be (u64)->void".into()));
                        }
                    } else if let Some(signature)=effects.get(callee){
                        if &signature.arguments!=arguments||&signature.result!=result{
                            return Err(Error::InvalidPlan(format!("Shared effect signature mismatch: {callee}")));
                        }
                    } else if builtins::is_builtin(callee) || builtins::is_local_actor(callee)
                        || !plan.functions.contains_key(callee) {
                        return Err(Error::InvalidPlan(format!("async Shell has no driver for {callee}")));
                    }
                }
            }
        }
        let functions = plan.functions.into_iter().map(|(name, function)| {
            let segments = function.segments.into_iter().map(|segment|{
                let parameters=segment.plan.functions.iter().find(|entry|entry.name==segment.plan.entry).unwrap().signature.parameters.len();
                Ok(Segment { program: SessionProgram::new(segment.plan)?, exit: segment.exit,parameters })})
                .collect::<Result<Vec<_>, Error>>()?;
            Ok((name, Function { segments }))
        }).collect::<Result<BTreeMap<_, _>, Error>>()?;
        Ok(Self { entry: plan.entry, functions,effects })
    }

    /// Execute one serial submission. Failures discard the complete candidate
    /// binding vector and reply, preserving captured output and cumulative
    /// statistics. The caller retains ownership of its previously saved values.
    pub fn run(&self, parameters: &[Value], options: Options) -> SessionOutcome {
        self.run_with_effects(parameters,options,None)
    }
    pub fn run_with_effects<'a>(&'a self,parameters:&[Value],options:Options,effects:Option<&'a mut dyn Effects>)->SessionOutcome{
        let mut runner = Runner { program: self, options,
            parents: Vec::new(), output: Vec::new(), stats: Stats::default(),effects };
        let (reply, bindings, error) = match runner.execute(parameters) {
            Ok((reply, bindings)) => (reply, bindings, None),
            Err(error) => (None, Vec::new(), Some(error)),
        };
        SessionOutcome { outcome: Outcome { reply, output: runner.output,
            stats: runner.stats, error }, bindings }
    }
}

enum Inputs<'a> { Borrowed(&'a [Value]), Owned(Vec<Value>) }
impl Inputs<'_> {
    fn as_slice(&self) -> &[Value] { match self { Self::Borrowed(values) => values, Self::Owned(values) => values } }
    fn bytes(&self) -> Result<usize, Error> {
        match self { Self::Borrowed(_) => Ok(0), Self::Owned(values) => values_bytes(values) }
    }
}
struct Parent<'a> { function: &'a Function, next: usize, carry: Vec<Value>, bind_result: bool }
struct Runner<'a> {
    program: &'a Program, options: Options,
    parents: Vec<Parent<'a>>, output: Vec<u8>, stats: Stats,
    effects:Option<&'a mut dyn Effects>,
}
fn add(left: usize, right: usize) -> Result<usize, Error> { left.checked_add(right).ok_or(Error::MemoryExceeded) }
fn slots(count: usize, width: usize) -> Result<usize, Error> { count.checked_mul(width).ok_or(Error::MemoryExceeded) }
fn values_bytes(values: &Vec<Value>) -> Result<usize, Error> {
    let mut bytes = slots(values.capacity().saturating_sub(values.len()), size_of::<Value>())?;
    for value in values { bytes = add(bytes, crate::eval::logical_value_bytes(value).map_err(Error::from)?)?; }
    Ok(bytes)
}
fn reply_bytes(value: &Option<Value>) -> Result<usize, Error> {
    value.as_ref().map_or(Ok(0), |value| crate::eval::logical_value_bytes(value).map_err(Error::from))
}

impl<'a> Runner<'a> {
    fn control(&self) -> Result<(), Error> {
        if self.options.cancel.as_ref().is_some_and(|cancel| cancel.load(Ordering::Acquire)) { return Err(Error::Cancelled); }
        if self.options.deadline.is_some_and(|deadline| Instant::now() >= deadline) { return Err(Error::DeadlineExceeded); }
        Ok(())
    }
    fn charge(&mut self, work: u64) -> Result<(), Error> {
        self.control()?;
        self.stats.fuel_used = self.stats.fuel_used.saturating_add(work); Ok(())
    }
    fn memory(&mut self, bytes: usize) -> Result<(), Error> {
        if bytes > self.options.max_memory_bytes { return Err(Error::MemoryExceeded); }
        self.stats.peak_memory_bytes = self.stats.peak_memory_bytes.max(bytes); Ok(())
    }
    fn parent_bytes(&self) -> Result<usize, Error> {
        let mut bytes = slots(self.parents.capacity(), size_of::<Parent<'_>>())?;
        for parent in &self.parents { bytes = add(bytes, values_bytes(&parent.carry)?)?; }
        Ok(bytes)
    }
    fn retained_bytes(&self, values: &Vec<Value>, reply: &Option<Value>) -> Result<usize, Error> {
        add(add(add(self.parent_bytes()?, self.output.capacity())?, values_bytes(values)?)?, reply_bytes(reply)?)
    }
    fn partition(&mut self, values: Vec<Value>, count: usize) -> Result<(Vec<Value>, Vec<Value>), Error> {
        if count > values.len() { return Err(Error::InvalidPlan("async boundary has too few argument values".into())); }
        // Reserve the two destination vectors while the source vector is still
        // live. Values themselves are moved; no Owned payload is copied.
        let bytes = self.retained_bytes(&values, &None)?;
        self.memory(add(bytes, slots(values.len(), size_of::<Value>())?)?)?;
        self.charge(values.len() as u64)?;
        let mut arguments = Vec::new(); let mut carry = Vec::new();
        arguments.try_reserve_exact(count).map_err(|_| Error::MemoryExceeded)?;
        carry.try_reserve_exact(values.len() - count).map_err(|_| Error::MemoryExceeded)?;
        self.memory(add(bytes, slots(add(arguments.capacity(), carry.capacity())?, size_of::<Value>())?)?)?;
        for (index, value) in values.into_iter().enumerate() {
            if index < count { arguments.push(value); } else { carry.push(value); }
        }
        Ok((arguments, carry))
    }
    fn project(&mut self, values: Vec<Value>, edge: &celc_async_mir::control::Edge) -> Result<Vec<Value>, Error> {
        let bytes = self.retained_bytes(&values, &None)?;
        self.memory(add(bytes, slots(edge.slots.len(), size_of::<Value>())?)?)?;
        self.charge(values.len() as u64 + 1)?;
        let mut inputs = Vec::new(); inputs.try_reserve_exact(edge.slots.len()).map_err(|_| Error::MemoryExceeded)?;
        self.memory(add(bytes, slots(inputs.capacity(), size_of::<Value>())?)?)?;
        let mut projection = edge.slots.iter().copied().peekable();
        for (index, value) in values.into_iter().enumerate() {
            if projection.peek() == Some(&index) { inputs.push(value); projection.next(); }
        }
        if projection.next().is_some() { return Err(Error::InvalidPlan("async branch projection out of range".into())); }
        Ok(inputs)
    }
    fn timer(&mut self, arguments: &[Value]) -> Result<(), Error> {
        let [Value::U64(milliseconds)] = arguments else {
            return Err(Error::InvalidValue("async Shell timer requires one u64 argument".into()));
        };
        self.control()?;
        let until = Instant::now().checked_add(Duration::from_millis(*milliseconds))
            .ok_or_else(|| Error::InvalidValue("async Shell timer duration exceeds clock range".into()))?;
        loop {
            self.control()?;
            let now = Instant::now();
            if now >= until { return Ok(()); }
            let mut wait = until.saturating_duration_since(now).min(Duration::from_millis(10));
            if let Some(deadline) = self.options.deadline { wait = wait.min(deadline.saturating_duration_since(now)); }
            if !wait.is_zero() { std::thread::sleep(wait); }
        }
    }
    fn execute(&mut self, parameters: &[Value]) -> Result<(Option<Value>, Vec<Value>), Error> {
        let program = self.program;
        let mut function = program.functions.get(&program.entry)
            .ok_or_else(|| Error::InvalidPlan("missing async Shell entry".into()))?;
        let mut index = 0usize;
        let mut inputs = Inputs::Borrowed(parameters);
        loop {
            self.control()?;
            let segment = function.segments.get(index)
                .ok_or_else(|| Error::InvalidPlan("async Shell segment is missing".into()))?;
            let resources=self.effects.as_deref().map_or(Ok(0),|effects|effects.retained_bytes())?;
            let held = add(add(self.parent_bytes()?, inputs.bytes()?)?,resources)?;
            self.memory(add(held, self.output.capacity())?)?;
            if self.parents.len() >= self.options.max_depth { return Err(Error::DepthExceeded); }
            let mut options = self.options.clone();
            options.max_memory_bytes -= held;
            options.max_depth -= self.parents.len();
            let returned = segment.program.run_with_output(inputs.as_slice(), options, std::mem::take(&mut self.output));
            // Previous inputs remain alive during the compiled frame's budgeted
            // parameter copies, but can be dropped before moving its returns.
            drop(inputs);
            self.output = returned.outcome.output;
            self.stats.backend = returned.outcome.stats.backend;
            self.stats.jit_frames = returned.outcome.stats.jit_frames;
            self.stats.fuel_used += returned.outcome.stats.fuel_used;
            self.stats.steps = self.stats.steps.saturating_add(returned.outcome.stats.steps);
            self.stats.max_depth = self.stats.max_depth.max(self.parents.len().saturating_add(returned.outcome.stats.max_depth));
            self.stats.peak_memory_bytes = self.stats.peak_memory_bytes.max(held.saturating_add(returned.outcome.stats.peak_memory_bytes));
            if let Some(error) = returned.outcome.error { return Err(error); }
            self.control()?;
            self.memory(self.retained_bytes(&returned.bindings, &returned.outcome.reply)?)?;
            self.charge(1)?;
            self.stats.steps = self.stats.steps.saturating_add(1);
            match &segment.exit {
                session::Exit::Complete => {
                    if let Some(mut parent) = self.parents.pop() {
                        if !returned.bindings.is_empty() { return Err(Error::InvalidPlan("async helper returned Shell bindings".into())); }
                        if parent.bind_result {
                            let reply = returned.outcome.reply.ok_or_else(|| Error::InvalidPlan("async await result is missing".into()))?;
                            let growth = if parent.carry.len() == parent.carry.capacity() { size_of::<Value>() } else { 0 };
                            let bytes = add(add(add(self.parent_bytes()?, self.output.capacity())?, values_bytes(&parent.carry)?)?,
                                crate::eval::logical_value_bytes(&reply).map_err(Error::from)?)?;
                            self.memory(add(bytes, growth)?)?;
                            let old_capacity = parent.carry.capacity();
                            parent.carry.try_reserve_exact(1).map_err(|_| Error::MemoryExceeded)?;
                            self.memory(add(bytes, slots(parent.carry.capacity() - old_capacity, size_of::<Value>())?)?)?;
                            parent.carry.push(reply);
                        }
                        function = parent.function; index = parent.next; inputs = Inputs::Owned(parent.carry);
                    } else {
                        self.control()?;
                        return Ok((returned.outcome.reply, returned.bindings));
                    }
                }
                session::Exit::Await { callee, arguments, bind_result, next, .. } => {
                    if returned.outcome.reply.is_some() { return Err(Error::InvalidPlan("async await boundary returned a reply".into())); }
                    let (arguments, mut carry) = self.partition(returned.bindings, arguments.len())?;
                    if callee == builtins::SLEEP_MS {
                        self.timer(&arguments)?;
                        index = *next; inputs = Inputs::Owned(carry);
                    } else if let Some(signature)=program.effects.get(callee){
                        for (shape,value) in signature.arguments.iter().zip(&arguments){shape.validate_value(value).map_err(|e|Error::InvalidValue(e.0))?;}
                        let held=add(add(self.parent_bytes()?,self.output.capacity())?,values_bytes(&carry)?)?;
                        self.memory(held)?;
                        let mut options=self.options.clone();
                        options.max_memory_bytes=options.max_memory_bytes.saturating_sub(held);
                        options.max_depth=options.max_depth.saturating_sub(self.parents.len()+1);
                        if options.max_depth==0{return Err(Error::DepthExceeded);}
                        let result=self.effects.as_deref_mut().ok_or_else(||Error::InvalidPlan("Shared backend is not attached".into()))?.invoke(callee,arguments,options)?;
                        self.stats.fuel_used=self.stats.fuel_used.saturating_add(result.stats.fuel_used);
                        self.stats.steps=self.stats.steps.saturating_add(result.stats.steps);
                        self.stats.max_depth=self.stats.max_depth.max(self.parents.len()+1+result.stats.max_depth);
                        self.memory(held.saturating_add(result.stats.peak_memory_bytes))?;
                        if let Some(error)=result.error{return Err(error);}
                        self.control()?;
                        match (&signature.result,&result.reply){
                            (Some(shape),Some(value))=>shape.validate_value(value).map_err(|e|Error::InvalidValue(e.0))?,
                            (None,None)=>{},_=>return Err(Error::InvalidPlan("Shared driver returned the wrong result".into())),
                        }
                        if *bind_result{carry.push(result.reply.ok_or_else(||Error::InvalidPlan("Shared result is missing".into()))?);}
                        self.memory(self.retained_bytes(&carry,&None)?)?;
                        index= *next;inputs=Inputs::Owned(carry);
                    } else {
                        if self.parents.len() + 1 >= self.options.max_depth { return Err(Error::DepthExceeded); }
                        let target = program.functions.get(callee)
                            .ok_or_else(|| Error::InvalidPlan(format!("unknown async Shell callee {callee}")))?;
                        let bytes = add(add(add(self.parent_bytes()?, self.output.capacity())?, values_bytes(&arguments)?)?, values_bytes(&carry)?)?;
                        let growth = if self.parents.len() == self.parents.capacity() { size_of::<Parent<'_>>() } else { 0 };
                        self.memory(add(bytes, growth)?)?;
                        let old_capacity = self.parents.capacity();
                        self.parents.try_reserve_exact(1).map_err(|_| Error::MemoryExceeded)?;
                        self.memory(add(bytes, slots(self.parents.capacity() - old_capacity, size_of::<Parent<'_>>())?)?)?;
                        self.parents.push(Parent { function, next: *next, carry, bind_result: *bind_result });
                        function = target; index = 0; inputs = Inputs::Owned(arguments);
                    }
                }
                session::Exit::Jump { next, .. } => {
                    if returned.outcome.reply.is_some() { return Err(Error::InvalidPlan("async jump returned a reply".into())); }
                    index = *next; inputs = Inputs::Owned(returned.bindings);
                }
                session::Exit::Match{targets}=>{
                    let Some(Value::Variant{tag,payload:Some(payload)})=returned.outcome.reply else{return Err(Error::InvalidPlan("async match packet is missing".into()))};
                    let next=*targets.get(tag as usize).ok_or_else(||Error::InvalidPlan("async match tag out of range".into()))?;
                    let Value::Record(mut values)=*payload else{return Err(Error::InvalidPlan("async match input record is missing".into()))};
                    if function.segments[next].parameters==0{values.clear();}
                    index=next;inputs=Inputs::Owned(values);
                },
                session::Exit::Branch { yes, no, .. } => {
                    let Some(Value::Bool(condition)) = returned.outcome.reply else {
                        return Err(Error::InvalidPlan("async branch did not return a bool".into()));
                    };
                    let edge = if condition { yes } else { no };
                    index = edge.target; inputs = Inputs::Owned(self.project(returned.bindings, edge)?);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicBool};
    use celc_parser::Item;

    fn plan(source: &str, retained: &[&str]) -> session::Program {
        let ast = celc_parser::parse(source).unwrap();
        let entry = ast.items.iter().find_map(|item| match item {
            Item::Function(function) if function.name == "entry" => Some(function), _ => None,
        }).unwrap();
        let bindings = retained.iter().map(|name|
            entry.params.iter().find(|parameter| &parameter.name == name).unwrap().clone()).collect::<Vec<_>>();
        session::lower(&ast, "entry", &bindings).unwrap()
    }
    fn program(source: &str, retained: &[&str]) -> Program { Program::new(plan(source, retained)).unwrap() }

    #[test]
    fn sixty_four_values_survive_timer_and_return_independently() {
        let names = (0..64).map(|index| format!("v{index}")).collect::<Vec<_>>();
        let parameters = names.iter().map(|name| format!("{name}:i64")).collect::<Vec<_>>().join(",");
        let source = format!("async fn entry({parameters})->i64 {{ v0+=1; await std::time::sleep_ms(0); return v0; }}");
        let program = program(&source, &names.iter().map(String::as_str).collect::<Vec<_>>());
        let values = (0..64).map(Value::I64).collect::<Vec<_>>();
        let returned = program.run(&values, Options::default());
        assert_eq!(returned.outcome.error, None);
        assert_eq!(returned.outcome.stats.backend, "cranelift-jit");
        assert_eq!(returned.outcome.reply, Some(Value::I64(1)));
        assert_eq!(returned.bindings.len(), 64);
        assert_eq!(returned.bindings[0], Value::I64(1));
        assert_eq!(returned.bindings[63], Value::I64(63));
        assert_eq!(values[0], Value::I64(0));
    }

    const CALLS: &str = "async fn helper(n:i64)->i64 { print(\"inner\"); await std::time::sleep_ms(0); return n+1; } \
        async fn entry(n:i64)->i64 { print(\"before\"); answer:i64=await helper(n); print(\"after\"); return answer; }";

    #[test]
    fn calls_share_output_and_fuel_without_replaying_previous_segments() {
        let program = program(CALLS, &["n"]);
        let returned = program.run(&[Value::I64(4)], Options::default());
        assert_eq!(returned.outcome.error, None);
        assert_eq!(returned.outcome.reply, Some(Value::I64(5)));
        assert_eq!(returned.bindings, vec![Value::I64(4)]);
        assert_eq!(returned.outcome.output, b"beforeinnerafter");
        assert!(returned.outcome.stats.max_depth >= 2);
        assert!(returned.outcome.stats.fuel_used > 0);
    }

    #[test]
    fn output_depth_and_memory_failures_publish_no_bindings() {
        let calls = program(CALLS, &["n"]);
        let failure = calls.run(&[Value::I64(4)], Options { max_output_bytes: 11, ..Options::default() });
        assert_eq!(failure.outcome.error, Some(Error::OutputExceeded));
        assert_eq!(failure.outcome.output, b"beforeinner");
        assert!(failure.bindings.is_empty());
        let failure = calls.run(&[Value::I64(4)], Options { max_memory_bytes: 1, ..Options::default() });
        assert_eq!(failure.outcome.error, Some(Error::MemoryExceeded));
        assert!(failure.bindings.is_empty());
        let recursive = program("async fn again(value:i64)->i64 { return await again(value); } \
            async fn entry(value:i64)->i64 { return await again(value); }", &["value"]);
        let failure = recursive.run(&[Value::I64(4)], Options { max_depth: 4, ..Options::default() });
        assert_eq!(failure.outcome.error, Some(Error::DepthExceeded));
        assert!(failure.outcome.stats.max_depth <= 4);
        assert!(failure.bindings.is_empty());
    }

    #[test]
    fn deadline_and_cancellation_discard_waiting_submission() {
        let timer = program("async fn entry(value:i64) { await std::time::sleep_ms(1000); }", &["value"]);
        let deadline = timer.run(&[Value::I64(1)], Options { deadline: Some(Instant::now() + Duration::from_millis(20)), ..Options::default() });
        assert_eq!(deadline.outcome.error, Some(Error::DeadlineExceeded));
        assert!(deadline.bindings.is_empty());
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancel);
        let thread = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(20)); trigger.store(true, Ordering::Release); });
        let cancelled = timer.run(&[Value::I64(1)], Options { cancel: Some(cancel), ..Options::default() });
        thread.join().unwrap();
        assert_eq!(cancelled.outcome.error, Some(Error::Cancelled));
        assert!(cancelled.bindings.is_empty());
        assert!(cancelled.outcome.reply.is_none());
    }

    #[test]
    fn constructor_rejects_mutated_unknown_effect_and_timer_signature() {
        let valid = plan("async fn entry() { await std::time::sleep_ms(0); }", &[]);
        let mut unknown = valid.clone();
        let session::Exit::Await { callee, .. } = &mut unknown.functions.get_mut("entry").unwrap().segments[0].exit else { panic!("await expected"); };
        *callee = "std::fs::read_text".into();
        assert!(matches!(Program::new(unknown), Err(Error::InvalidPlan(_))));
        let mut wrong_signature = valid;
        let session::Exit::Await { arguments, .. } = &mut wrong_signature.functions.get_mut("entry").unwrap().segments[0].exit else { panic!("await expected"); };
        *arguments = vec![ValueShape::I64];
        assert!(matches!(Program::new(wrong_signature), Err(Error::InvalidPlan(_))));
    }
    #[test]
    fn shared_effects_require_exact_registered_signatures_and_a_host(){
        let mut graph=plan("async fn entry(){await std::time::sleep_ms(0);}",&[]);
        let session::Exit::Await{callee,..}=&mut graph.functions.get_mut("entry").unwrap().segments[0].exit else{panic!("await expected")};
        let effect="__cel_local_op_ref_cancel_request_0";*callee=effect.into();
        assert!(Program::new(graph.clone()).is_err());
        let signatures=BTreeMap::from([(effect.into(),EffectSignature{arguments:vec![ValueShape::U64],result:None})]);
        let mut wrong=signatures.clone();wrong.get_mut(effect).unwrap().arguments=vec![ValueShape::I64];
        assert!(Program::new_with_effects(graph.clone(),wrong).is_err());
        let p=Program::new_with_effects(graph,signatures).unwrap();
        assert!(matches!(p.run(&[],Options::default()).outcome.error,Some(Error::InvalidPlan(_))));
        struct Host{calls:usize,invalid:bool}
        impl Effects for Host{fn invoke(&mut self,_:&str,arguments:Vec<Value>,_:Options)->Result<EffectResult,Error>{
            assert_eq!(arguments,vec![Value::U64(0)]);self.calls+=1;
            Ok(EffectResult{reply:self.invalid.then_some(Value::U64(1)),stats:Stats{fuel_used:3,..Default::default()},error:None})
        }}
        let mut host=Host{calls:0,invalid:false};
        assert_eq!(p.run_with_effects(&[],Options::default(),Some(&mut host)).outcome.error,None);assert_eq!(host.calls,1);
        host.invalid=true;assert!(matches!(p.run_with_effects(&[],Options::default(),Some(&mut host)).outcome.error,Some(Error::InvalidPlan(_))));
    }

    #[test]
    fn structured_loops_preserve_state_and_do_not_grow_parent_depth() {
        let graph = program("async fn step(n:i64)->i64{await std::time::sleep_ms(0);return n+1;} \
            async fn entry(n:i64)->i64{total=0;while n<5{n+=1,if n==2 -> begin continue; end end, next=await step(n),total+=next,if total>10 -> begin break; end end }return total;}", &["n"]);
        let returned = graph.run(&[Value::I64(0)], Options::default());
        assert_eq!(returned.outcome.error, None);
        assert_eq!(returned.outcome.reply, Some(Value::I64(11)));
        assert_eq!(returned.bindings, vec![Value::I64(4)]);
        assert_eq!(returned.outcome.stats.max_depth, 2);
        assert!(returned.outcome.stats.fuel_used > 0);
    }
    #[test]
    fn for_await_reads_snapshot_and_early_return_skips_unselected_output() {
        let graph = program("async fn entry()->u64{texts:Vec<String>=vec_new();vec_push(texts,\"a\");vec_push(texts,\"bb\");count:u64=0; \
            for text in texts{await std::time::sleep_ms(0),count+=len(text),vec_clear(texts)}if count==3 -> begin return count; end end print(\"wrong\");await std::time::sleep_ms(0);return 0;}", &[]);
        let returned = graph.run(&[], Options::default());
        assert_eq!(returned.outcome.error, None);
        assert_eq!(returned.outcome.reply, Some(Value::U64(3)));
        assert!(returned.outcome.output.is_empty());
    }
    #[test]
    fn infinite_async_loop_is_bounded_by_cancellation() {
        let graph = program("async fn entry(value:i64){while true{await std::time::sleep_ms(0),value+=1}}", &["value"]);
        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancel);
        let thread = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(20)); trigger.store(true, Ordering::Release); });
        let failed = graph.run(&[Value::I64(0)], Options { cancel: Some(cancel), ..Options::default() });
        thread.join().unwrap();
        assert_eq!(failed.outcome.error, Some(Error::Cancelled));
        assert!(failed.bindings.is_empty() && failed.outcome.reply.is_none());
        assert_eq!(failed.outcome.stats.max_depth, 1);
    }
    #[test]
    fn continued_output_limit_failure_preserves_existing_stdout() {
        let ast = celc_parser::parse("fn entry() {}").unwrap();
        let plan = celc_mir::nested::session::lower(&ast, "entry", &[]).unwrap();
        let program = SessionProgram::new(plan).unwrap();
        let failed = program.run_with_output(&[], Options { max_output_bytes: 2, ..Options::default() }, b"prior".to_vec());
        assert_eq!(failed.outcome.error, Some(Error::OutputExceeded));
        assert_eq!(failed.outcome.output, b"prior");
        assert!(failed.bindings.is_empty());
        let mut output = Vec::with_capacity(1024); output.extend_from_slice(b"x");
        let failed = program.run_with_output(&[], Options { max_memory_bytes: 512, ..Options::default() }, output);
        assert_eq!(failed.outcome.error, Some(Error::MemoryExceeded));
        assert_eq!(failed.outcome.output, b"x");
    }
}
