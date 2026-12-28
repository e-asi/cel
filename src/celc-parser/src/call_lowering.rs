//! Shared declaration/call binding, after lexical/module name resolution.
//! Default helpers own their lexical context. Generic argument permutations
//! become on-demand typed adapters, not untyped caller temporaries.
use super::*;
use std::collections::{HashMap,HashSet};

pub const DEFAULT_PARAM_MARKER:&str="__cel_default_param_";
pub const NAMED_ORDER_MARKER:&str="__cel_named_order_";
pub fn is_default_helper(name:&str)->bool{
    name.contains(DEFAULT_PARAM_MARKER)||name.starts_with("__cel_param_default_")||super::record_lowering::field_helper_parts(name).is_some()
}
pub fn default_helper_name(function:&str,index:usize)->String{
    format!("{function}{DEFAULT_PARAM_MARKER}{index}")
}
pub fn base_name(name:&str)->&str{
    name.rsplit_once("__cel_arity_").filter(|(_,n)|!n.is_empty()&&n.bytes().all(|b|b.is_ascii_digit())).map_or(name,|(base,_)|base)
}
pub fn is_named_marker(name:&str)->bool{name==lc_sugar_ext::NAMED_ARG_MARKER}
pub fn named_argument(expr:&Expr)->Option<(&str,&Expr,Range<usize>,bool)>{
    if let Expr::Call{callee,arguments}=expr{
        if matches!(callee.as_ref(),Expr::Variable(n)if is_named_marker(n)){
            if let [Expr::String(name),value,Expr::UnsignedInteger(start),Expr::UnsignedInteger(end),Expr::Boolean(explicit)]=arguments.as_slice(){
                return Some((name,value,*start as usize..*end as usize,*explicit));
            }
        }
    }
    None
}
/// Resolve supplied argument indices, preserving their source order.
pub fn bind_arguments(params:&[String],defaults:&[bool],args:&[Expr])->Result<Vec<usize>,String>{
    let mut used=vec![false;params.len()];
    let mut named=false;
    let mut positions=None;
    let mut order=Vec::with_capacity(args.len());
    for arg in args{
        let index=if let Some((name,_,_,_))=named_argument(arg){
            named=true;
            // Build the index only for a named call. Positional calls keep
            // their existing allocation-free lookup path.
            let positions=positions.get_or_insert_with(||{
                params.iter().enumerate().map(|(i,p)|(p.as_str(),i)).collect::<HashMap<_,_>>()
            });
            positions.get(name).copied().ok_or_else(||format!("unknown named argument '{name}'"))?
        }else{
            if named{return Err("positional argument cannot follow named argument".into());}
            order.len()
        };
        if index>=used.len(){return Err("too many arguments".into());}
        if used[index]{return Err(format!("duplicate argument for parameter '{}'",params[index]));}
        used[index]=true;order.push(index);
    }
    for (i,seen) in used.into_iter().enumerate(){
        if !seen&&!defaults.get(i).copied().unwrap_or(false){return Err(format!("missing required argument '{}'",params[i]));}
    }
    Ok(order)
}
fn type_mentions(ty:&Type,name:&str)->bool{
    ty.name==name||ty.name.strip_prefix(name).is_some_and(|rest|rest.starts_with("::"))
        ||ty.arguments.iter().any(|t|type_mentions(t,name))
}
fn text_mentions(text:&str,name:&str)->bool{
    text.split(|c:char|!c.is_ascii_alphanumeric()&&c!='_').any(|word|word==name)
}
pub(super) fn default_generics(f:&Function,ty:&Type)->(Vec<String>,Vec<Option<String>>,Vec<WherePredicate>){
    let mut needed:HashSet<&str>=f.type_params.iter().filter(|n|type_mentions(ty,n)).map(String::as_str).collect();
    loop{
        let before=needed.len();
        for (n,bound) in f.type_params.iter().zip(&f.type_bounds){
            if needed.contains(n.as_str()){
                if let Some(bound)=bound{for dep in &f.type_params{if text_mentions(bound,dep){needed.insert(dep);}}}
            }
        }
        for predicate in &f.where_clause{
            if needed.iter().any(|n|type_mentions(&predicate.ty,n)||text_mentions(&predicate.bound,n)){
                for dep in &f.type_params{if type_mentions(&predicate.ty,dep)||text_mentions(&predicate.bound,dep){needed.insert(dep);}}
            }
        }
        if needed.len()==before{break;}
    }
    let (params,bounds)=f.type_params.iter().zip(&f.type_bounds).filter(|(n,_)|needed.contains(n.as_str())).map(|(n,b)|(n.clone(),b.clone())).unzip();
    let predicates=f.where_clause.iter().filter(|p|needed.iter().any(|n|type_mentions(&p.ty,n)||text_mentions(&p.bound,n))).cloned().collect();
    (params,bounds,predicates)
}
#[derive(Clone)]
struct DefaultValue{symbol:String,literal:Option<Expr>}
#[derive(Clone)]
struct Spec{
    name:String,params:Vec<Parameter>,names:Vec<String>,defaults:Vec<Option<DefaultValue>>,
    default_mask:Vec<bool>,type_params:Vec<String>,type_bounds:Vec<Option<String>>,
    where_clause:Vec<WherePredicate>,output:Option<Type>,is_async:bool,
}
impl Spec{
    fn default_expr(&self,i:usize)->Expr{
        let value=self.defaults[i].as_ref().expect("bound default");
        value.literal.clone().unwrap_or_else(||Expr::Call{callee:Box::new(Expr::Variable(value.symbol.clone())),arguments:Vec::new()})
    }
}
#[derive(Default)]
struct Scope{names:HashSet<String>,added:Vec<String>}
impl Scope{
    fn insert(&mut self,n:&str){if self.names.insert(n.to_owned()){self.added.push(n.to_owned());}}
    fn mark(&self)->usize{self.added.len()}
    fn restore(&mut self,mark:usize){while self.added.len()>mark{self.names.remove(&self.added.pop().expect("scope name"));}}
}
struct Lower{
    specs:Vec<Spec>,by_name:HashMap<String,Vec<usize>>,
    generated:Vec<Function>,adapter_names:HashSet<String>,next:usize,
    expanded:usize,call_expanded:usize,errors:Vec<Diagnostic>,error_span:Range<usize>,
}
impl Lower{
    fn new(items:&[Item])->Self{
        let mut helpers=HashMap::new();
        for item in items{
            if let Item::Function(f)=item{
                if is_default_helper(&f.name){
                    let literal=if f.type_params.is_empty(){
                        match f.body.as_slice(){
                            [Statement::Return(Some(v @ (Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)|Expr::Float(_)|Expr::Boolean(_)|Expr::Char(_)|Expr::Atom(_))))]=>Some(v.clone()),
                            // A large literal belongs in its declaration helper,
                            // not in every omitted-argument call site.
                            [Statement::Return(Some(v @ Expr::String(text)))] if text.len()<=256=>Some(v.clone()),
                            _=>None,
                        }
                    }else{None};
                    helpers.insert(f.name.as_str(),literal);
                }
            }
        }
        let mut lower=Self{specs:Vec::new(),by_name:HashMap::new(),generated:Vec::new(),adapter_names:HashSet::new(),next:0,expanded:0,call_expanded:0,errors:Vec::new(),error_span:0..0};
        for item in items{
            let Item::Function(f)=item else{continue;};
            lower.adapter_names.insert(f.name.clone());
            if is_default_helper(&f.name){continue;}
            let defaults:Vec<_>=if helpers.is_empty(){vec![None;f.params.len()]}else{(0..f.params.len()).map(|i|{
                let symbol=default_helper_name(&f.name,i);
                helpers.get(symbol.as_str()).map(|literal|DefaultValue{symbol,literal:literal.clone()})
            }).collect()};
            let spec=Spec{name:f.name.clone(),params:f.params.clone(),names:f.params.iter().map(|p|p.name.clone()).collect(),
                default_mask:defaults.iter().map(Option::is_some).collect(),defaults,type_params:f.type_params.clone(),
                type_bounds:f.type_bounds.clone(),where_clause:f.where_clause.clone(),output:f.output.clone(),is_async:f.is_async};
            let index=lower.specs.len();lower.specs.push(spec);
            lower.by_name.entry(f.name.clone()).or_default().push(index);
            let base=base_name(&f.name);
            if base!=f.name{lower.by_name.entry(base.to_owned()).or_default().push(index);}
        }
        lower
    }
    fn error(&mut self,message:String){if self.errors.len()<64{self.errors.push(Diagnostic{span:self.error_span.clone(),message});}}
    fn function(&mut self,f:&mut Function,implicit:Option<&str>){
        let mut scope=Scope::default();
        for p in &f.params{scope.insert(&p.name);}
        if let Some(n)=implicit{scope.insert(n);}
        self.body(&mut f.body,&mut scope);
    }
    fn body(&mut self,body:&mut [Statement],scope:&mut Scope){
        let mark=scope.mark();
        for stmt in body{
            match stmt{
                Statement::Let{name,value,..}=>{self.expr(value,scope);scope.insert(name);}
                Statement::Return(Some(e))|Statement::Expr(e)=>self.expr(e,scope),
                Statement::Block(body)=>self.body(body,scope),
                Statement::If{condition,then_body,else_body}=>{self.expr(condition,scope);self.body(then_body,scope);self.body(else_body,scope);}
                Statement::While{condition,body}=>{self.expr(condition,scope);self.body(body,scope);}
                Statement::For{name,iterable,body}=>{self.expr(iterable,scope);let m=scope.mark();scope.insert(name);self.body(body,scope);scope.restore(m);}
                Statement::Match{scrutinee,arms}=>self.arms(scrutinee,arms,scope),
                Statement::Return(None)|Statement::Break|Statement::Continue=>{},
            }
        }
        scope.restore(mark);
    }
    fn arms(&mut self,scrutinee:&mut Expr,arms:&mut [MatchArm],scope:&mut Scope){
        self.expr(scrutinee,scope);
        for arm in arms{
            let mark=scope.mark();
            if let Pattern::Variant{binding:Some(name),..}=&arm.pattern{scope.insert(name);}
            self.body(&mut arm.body,scope);scope.restore(mark);
        }
    }
    fn expr(&mut self,expr:&mut Expr,scope:&mut Scope){
        match expr{
            Expr::Case{scrutinee,arms}=>self.arms(scrutinee,arms,scope),
            Expr::Try(t)=>{
                let mark=scope.mark();
                self.body(&mut t.body,scope);
                scope.restore(mark);
                if let Some((of_var,of_expr))=&mut t.of_matcher{
                    let mark=scope.mark();
                    scope.insert(of_var);
                    self.expr(of_expr,scope);
                    scope.restore(mark);
                }
                if let Some((catch_var,_,catch_expr))=&mut t.catch_matcher{
                    let mark=scope.mark();
                    scope.insert(catch_var);
                    self.expr(catch_expr,scope);
                    scope.restore(mark);
                }
                if !t.after_body.is_empty(){
                    let mark=scope.mark();
                    self.body(&mut t.after_body,scope);
                    scope.restore(mark);
                }
            }
            Expr::Comprehension{output,qualifiers}=>{
                let mark=scope.mark();
                for q in qualifiers{match q{
                    Qualifier::Generate{name,iterable}|Qualifier::BinaryGenerate{name,iterable}=>{self.expr(iterable,scope);scope.insert(name);}
                    Qualifier::MapGenerate{key,value,iterable}=>{self.expr(iterable,scope);scope.insert(key);scope.insert(value);}
                    Qualifier::Filter(e)=>self.expr(e,scope),
                }}
                match output{
                    ComprehensionOutput::List(e)=>self.expr(e,scope),
                    ComprehensionOutput::Map{key,value}=>{self.expr(key,scope);self.expr(value,scope);}
                    ComprehensionOutput::Binary(v)=>for e in v{self.expr(e,scope);},
                }
                scope.restore(mark);
            }
            Expr::Call{callee,arguments}=>{
                self.expr(callee,scope);
                for a in arguments.iter_mut(){
                    if named_argument(a).is_some(){
                        if let Expr::Call{arguments,..}=a{self.expr(&mut arguments[1],scope);}
                    }else{self.expr(a,scope);}
                }
                let span=arguments.iter().find_map(|a|named_argument(a).map(|(_,_,span,_)|span));
                let named=span.is_some();
                self.error_span=span.unwrap_or(0..0);
                let Expr::Variable(name)=callee.as_ref()else{
                    if named{self.error("named arguments require a resolved direct function".into());}
                    return;
                };
                if scope.names.contains(name){
                    if named{self.error(format!("named arguments are not supported for local callable {name}"));}
                    return;
                }
                if is_default_helper(name)||is_named_marker(name){return;}
                let Some(indices)=self.by_name.get(name)else{
                    if named{
                        // Preserve legacy module:CONST only for a plain colon marker.
                        let legacy=arguments.iter().all(|a|match named_argument(a){Some((_,Expr::Variable(_),_,false))=>true,Some(_)=>false,None=>true});
                        if legacy{
                            for a in arguments.iter_mut(){
                                if let Some((owner,Expr::Variable(member),_,false))=named_argument(a){
                                    *a=Expr::Field{base:Box::new(Expr::Variable(owner.into())),name:member.clone()};
                                }
                            }
                        }else{self.error(format!("unknown named-call target {name}"));}
                    }
                    return;
                };
                if !named&&indices.len()==1&&self.specs[indices[0]].params.len()==arguments.len(){
                    if name!=&self.specs[indices[0]].name{**callee=Expr::Variable(self.specs[indices[0]].name.clone());}
                    return;
                }
                let mut candidates=Vec::new();
                for &index in indices{
                    let spec=&self.specs[index];
                    if let Ok(order)=bind_arguments(&spec.names,&spec.default_mask,arguments){candidates.push((index,order));}
                }
                let exact=candidates.iter().filter(|(i,_)|self.specs[*i].params.len()==arguments.len()).count();
                if exact>0{candidates.retain(|(i,_)|self.specs[*i].params.len()==arguments.len());}
                if candidates.len()!=1{
                    if candidates.is_empty()&&indices.len()==1&&!named&&!self.specs[indices[0]].default_mask.iter().any(|v|*v){return;}
                    let detail=if indices.len()==1{let s=&self.specs[indices[0]];bind_arguments(&s.names,&s.default_mask,arguments).err().unwrap_or_default()}
                        else{"no unique overload matches supplied arguments".into()};
                    self.error(format!("{name}: {detail}"));return;
                }
                let (index,order)=candidates.pop().expect("one candidate");
                let reordered=order.iter().copied().ne(0..order.len());
                let omitted=order.len()!=self.specs[index].params.len();
                if !reordered&&!omitted{
                    **callee=Expr::Variable(self.specs[index].name.clone());
                    for arg in arguments.iter_mut(){Self::unwrap_arg(arg);}
                    return;
                }
                let spec=self.specs[index].clone();
                // Account for non-generic call-site expansion too, rather
                // than only charging the generated generic adapters.
                if spec.type_params.is_empty(){
                    let cost=spec.params.len().saturating_mul(if reordered{8}else{3});
                    if self.call_expanded.saturating_add(cost)>ast_budget::MAX_AST_NODES{
                        self.error("named/default call expansion budget exceeded".into());return;
                    }
                    self.call_expanded+=cost;
                }
                if !spec.type_params.is_empty(){
                    let adapter=if !reordered{default_arity_name(&spec.name,order.len())}
                    else{format!("{}{NAMED_ORDER_MARKER}{}",spec.name,order.iter().map(usize::to_string).collect::<Vec<_>>().join("_"))};
                    if !self.adapter_names.contains(&adapter){
                        self.expanded+=spec.params.len()*8;
                        self.adapter_names.insert(adapter.clone());
                        let params=order.iter().map(|i|spec.params[*i].clone()).collect::<Vec<_>>();
                        let supplied:HashSet<usize>=order.iter().copied().collect();
                        let mut body=Vec::new();
                        for (i,p) in spec.params.iter().enumerate(){
                            if !supplied.contains(&i){
                                body.push(Statement::Let{name:p.name.clone(),ty:Some(p.ty.clone()),value:spec.default_expr(i)});
                            }
                        }
                        let call=Expr::Call{callee:Box::new(Expr::Variable(spec.name.clone())),
                            arguments:spec.params.iter().map(|p|Expr::Variable(p.name.clone())).collect()};
                        if spec.output.is_some(){body.push(Statement::Return(Some(call)));}else{body.push(Statement::Expr(call));}
                        self.generated.push(Function{name:adapter.clone(),params,type_params:spec.type_params,type_bounds:spec.type_bounds,
                            where_clause:spec.where_clause,output:spec.output,is_async:spec.is_async,public:false,message_id:None,body});
                    }
                    **callee=Expr::Variable(adapter);
                    for arg in arguments.iter_mut(){Self::unwrap_arg(arg);}
                    return;
                }
                if !reordered{
                    for arg in arguments.iter_mut(){Self::unwrap_arg(arg);}
                    arguments.extend((order.len()..spec.params.len()).map(|i|spec.default_expr(i)));
                    **callee=Expr::Variable(spec.name);
                    return;
                }
                let mut slots:Vec<Option<Expr>>=(0..spec.params.len()).map(|_|None).collect();
                let mut body=Vec::with_capacity(order.len()+1);
                for (mut arg,index) in std::mem::take(arguments).into_iter().zip(order){
                    Self::unwrap_arg(&mut arg);
                    let name=format!("{TUPLE_BINDING_PREFIX}named_{}",self.next);self.next+=1;
                    body.push(Statement::Let{name:name.clone(),ty:Some(spec.params[index].ty.clone()),value:arg});
                    slots[index]=Some(Expr::Variable(name));
                }
                body.push(Statement::Expr(Expr::Call{callee:Box::new(Expr::Variable(spec.name.clone())),
                    arguments:slots.into_iter().enumerate().map(|(i,v)|v.unwrap_or_else(||spec.default_expr(i))).collect()}));
                *expr=Expr::Case{scrutinee:Box::new(Expr::Boolean(true)),arms:vec![MatchArm{pattern:Pattern::Wildcard,body}]};
            }
            _=>ast_walk::children(expr,&mut |child|self.expr(child,scope)),
        }
    }
    fn unwrap_arg(arg:&mut Expr){
        if named_argument(arg).is_some(){
            if let Expr::Call{arguments,..}=arg{*arg=arguments.swap_remove(1);}
        }
    }
}
pub fn finalize_calls_diagnostics(program:&mut Program)->Result<(),Vec<Diagnostic>>{
    ast_budget::validate_program(program).map_err(|e|vec![e])?;
    let mut lower=Lower::new(&program.items);
    for item in &mut program.items{
        match item{
            Item::Function(f)=>lower.function(f,None),
            Item::Actor(a)=>{
                let mut scope=Scope::default();for p in &a.params{scope.insert(&p.name);}
                for field in &mut a.state{lower.expr(&mut field.initial,&mut scope);}
                for h in &mut a.handlers{lower.function(h,Some("state"));}
                for u in &mut a.upgrades{let mut scope=Scope::default();scope.insert(&u.old_parameter);lower.body(&mut u.body,&mut scope);}
            }
        }
    }
    for t in &mut program.traits{for m in &mut t.methods{lower.function(&mut m.function,None);}}
    for i in &mut program.impls{for m in &mut i.methods{lower.function(m,None);}}
    if !lower.errors.is_empty(){return Err(lower.errors);}
    program.items.extend(lower.generated.into_iter().map(Item::Function));
    rewrite_apply_list_literals(program);
    ast_budget::validate_program(program).map_err(|e|vec![e])
}

fn resolve_apply_term_type(program: &Program) -> String {
    if let Some(name) = program.types.iter().find_map(|t| match t {
        TypeDecl::Enum(e)
            if (e.name == "Term" || e.name.ends_with("_Term"))
                && e.variants.iter().any(|v| v.name == "Atom")
                && e.variants.iter().any(|v| v.name == "Int") =>
        {
            Some(e.name.clone())
        }
        _ => None,
    }) {
        return name;
    }
    let imports_term = program
        .imports
        .iter()
        .any(|m| m == "std.term" || m == "term");
    if imports_term {
        "std::term::Term".into()
    } else if program.imports.is_empty() {
        "Term".into()
    } else {
        "std::term::Term".into()
    }
}

fn box_apply_term_expr(
    expr: Expr,
    term_ty: &str,
    stmts: &mut Vec<Statement>,
    seq: &mut usize,
) -> Expr {
    let ctor = |variant: &str, args: Vec<Expr>| Expr::Call {
        callee: Box::new(Expr::Variable(format!("{term_ty}::{variant}"))),
        arguments: args,
    };
    match expr {
        Expr::Integer(n) => ctor("Int", vec![Expr::Integer(n)]),
        Expr::UnsignedInteger(n) => ctor("UInt", vec![Expr::UnsignedInteger(n)]),
        Expr::Float(s) => ctor("Float", vec![Expr::Float(s)]),
        Expr::Boolean(b) => ctor("Bool", vec![Expr::Boolean(b)]),
        Expr::String(s) => ctor("Str", vec![Expr::String(s)]),
        Expr::Atom(a) => ctor("Atom", vec![Expr::Atom(a)]),
        Expr::Char(c) => ctor("Char", vec![Expr::Char(c)]),
        Expr::Unary { ref operator, ref operand } if operator == "-" => {
            if let Expr::Integer(_) = operand.as_ref() {
                ctor("Int", vec![expr])
            } else if let Expr::Float(_) = operand.as_ref() {
                ctor("Float", vec![expr])
            } else {
                expr
            }
        }
        Expr::Array(items) => {
            let tmp = format!("__cel_apply_list_{}", *seq);
            *seq += 1;
            stmts.push(Statement::Let {
                name: tmp.clone(),
                ty: Some(Type {
                    name: "Vec".into(),
                    arguments: vec![Type {
                        name: "Heap".into(),
                        arguments: vec![Type {
                            name: term_ty.into(),
                            arguments: Vec::new(),
                        }],
                    }],
                }),
                value: Expr::Call {
                    callee: Box::new(Expr::Variable("vec_new".into())),
                    arguments: Vec::new(),
                },
            });
            for item in items {
                let boxed = box_apply_term_expr(item, term_ty, stmts, seq);
                let hvar = format!("__cel_apply_h_{}", *seq);
                *seq += 1;
                stmts.push(Statement::Match {
                    scrutinee: Expr::Call {
                        callee: Box::new(Expr::Variable("heap_new".into())),
                        arguments: vec![boxed],
                    },
                    arms: vec![
                        MatchArm {
                            pattern: Pattern::Variant {
                                name: "Ok".into(),
                                binding: Some(hvar.clone()),
                            },
                            body: vec![Statement::Expr(Expr::Call {
                                callee: Box::new(Expr::Variable("vec_push".into())),
                                arguments: vec![Expr::Variable(tmp.clone()), Expr::Variable(hvar)],
                            })],
                        },
                        MatchArm {
                            pattern: Pattern::Wildcard,
                            body: Vec::new(),
                        },
                    ],
                });
            }
            ctor("List", vec![Expr::Variable(tmp)])
        }
        other => other,
    }
}

fn rewrite_apply_expr(expr: &mut Expr, term_ty: &str, seq: &mut usize) {
    match expr {
        Expr::Call { callee, arguments } => {
            rewrite_apply_expr(callee, term_ty, seq);
            for arg in arguments.iter_mut() {
                rewrite_apply_expr(arg, term_ty, seq);
            }
            let is_apply_target = match callee.as_ref() {
                Expr::Variable(name) => {
                    matches!(name.as_str(), "std::code::apply" | "std_code::apply" | "code::apply") || name.ends_with("3_std_4_code__apply")
                }
                Expr::Field { base, name } if name == "apply" => {
                    matches!(base.as_ref(), Expr::Variable(m) if matches!(m.as_str(), "std_code" | "code"))
                }
                _ => false,
            };
            if is_apply_target && arguments.len() == 3 {
                let mut unwrapped_items = None;
                {
                    let mut cur = &arguments[2];
                    while let Expr::Group(inner) = cur {
                        cur = inner;
                    }
                    if matches!(cur, Expr::Array(_)) {
                        let mut owned = std::mem::replace(&mut arguments[2], Expr::Boolean(false));
                        while let Expr::Group(inner) = owned {
                            owned = *inner;
                        }
                        if let Expr::Array(items) = owned {
                            unwrapped_items = Some(items);
                        }
                    }
                }
                if let Some(items) = unwrapped_items {
                    let tmp = format!("__cel_apply_args_{}", *seq);
                    *seq += 1;
                    let mut body = Vec::with_capacity(items.len() + 2);
                    body.push(Statement::Let {
                        name: tmp.clone(),
                        ty: Some(Type {
                            name: "Vec".into(),
                            arguments: vec![Type {
                                name: term_ty.into(),
                                arguments: Vec::new(),
                            }],
                        }),
                        value: Expr::Call {
                            callee: Box::new(Expr::Variable("vec_new".into())),
                            arguments: Vec::new(),
                        },
                    });
                    for item in items {
                        let boxed = box_apply_term_expr(item, term_ty, &mut body, seq);
                        body.push(Statement::Expr(Expr::Call {
                            callee: Box::new(Expr::Variable("vec_push".into())),
                            arguments: vec![Expr::Variable(tmp.clone()), boxed],
                        }));
                    }
                    body.push(Statement::Expr(Expr::Variable(tmp)));
                    arguments[2] = Expr::Case {
                        scrutinee: Box::new(Expr::Boolean(true)),
                        arms: vec![MatchArm {
                            pattern: Pattern::Wildcard,
                            body,
                        }],
                    };
                }
                if matches!(callee.as_ref(), Expr::Variable(name) if name.ends_with("3_std_4_code__apply")) {
                    **callee = Expr::Variable("std::code::apply".into());
                }
            }
        }
        Expr::Case { scrutinee, arms } => {
            rewrite_apply_expr(scrutinee, term_ty, seq);
            for arm in arms {
                rewrite_apply_stmts(&mut arm.body, term_ty, seq);
            }
        }
        other => {
            crate::ast_walk::children(other, &mut |child| rewrite_apply_expr(child, term_ty, seq));
        }
    }
}

fn rewrite_apply_stmts(stmts: &mut [Statement], term_ty: &str, seq: &mut usize) {
    for stmt in stmts {
        match stmt {
            Statement::Let { value, .. } | Statement::Expr(value) | Statement::Return(Some(value)) => {
                rewrite_apply_expr(value, term_ty, seq);
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(body) => rewrite_apply_stmts(body, term_ty, seq),
            Statement::If { condition, then_body, else_body } => {
                rewrite_apply_expr(condition, term_ty, seq);
                rewrite_apply_stmts(then_body, term_ty, seq);
                rewrite_apply_stmts(else_body, term_ty, seq);
            }
            Statement::While { condition, body } => {
                rewrite_apply_expr(condition, term_ty, seq);
                rewrite_apply_stmts(body, term_ty, seq);
            }
            Statement::For { iterable, body, .. } => {
                rewrite_apply_expr(iterable, term_ty, seq);
                rewrite_apply_stmts(body, term_ty, seq);
            }
            Statement::Match { scrutinee, arms } => {
                rewrite_apply_expr(scrutinee, term_ty, seq);
                for arm in arms {
                    rewrite_apply_stmts(&mut arm.body, term_ty, seq);
                }
            }
        }
    }
}

fn rewrite_apply_list_literals(program: &mut Program) {
    let term_ty = resolve_apply_term_type(program);
    let term_ty = term_ty.as_str();
    let mut seq = 0usize;
    for item in &mut program.items {
        match item {
            Item::Function(f) => rewrite_apply_stmts(&mut f.body, term_ty, &mut seq),
            Item::Actor(a) => {
                for field in &mut a.state {
                    rewrite_apply_expr(&mut field.initial, term_ty, &mut seq);
                }
                for h in &mut a.handlers {
                    rewrite_apply_stmts(&mut h.body, term_ty, &mut seq);
                }
                for u in &mut a.upgrades {
                    rewrite_apply_stmts(&mut u.body, term_ty, &mut seq);
                }
            }
        }
    }
    for t in &mut program.traits {
        for m in &mut t.methods {
            rewrite_apply_stmts(&mut m.function.body, term_ty, &mut seq);
        }
    }
    for i in &mut program.impls {
        for m in &mut i.methods {
            rewrite_apply_stmts(&mut m.body, term_ty, &mut seq);
        }
    }
}

pub fn finalize_calls(program:&mut Program)->Result<(),String>{
    finalize_calls_diagnostics(program).map_err(|errors|errors.into_iter().map(|e|format!("{}..{}: {}",e.span.start,e.span.end,e.message)).collect::<Vec<_>>().join("; "))
}

#[cfg(test)]
mod tests{
    use super::*;
    fn named(name:&str)->Expr{
        Expr::Call{callee:Box::new(Expr::Variable(lc_sugar_ext::NAMED_ARG_MARKER.into())),
            arguments:vec![Expr::String(name.into()),Expr::Integer(1),Expr::UnsignedInteger(0),Expr::UnsignedInteger(1),Expr::Boolean(true)]}
    }
    #[test]
    fn named_binding_keeps_source_order_and_rejects_invalid_calls(){
        let params=vec!["a".into(),"b".into(),"c".into()];
        let defaults=vec![false,true,true];
        assert_eq!(bind_arguments(&params,&defaults,&[named("c"),named("a")]).unwrap(),vec![2,0]);
        assert!(bind_arguments(&params,&defaults,&[named("a"),named("a")]).is_err());
        assert!(bind_arguments(&params,&defaults,&[named("a"),Expr::Integer(2)]).is_err());
        assert!(bind_arguments(&params,&defaults,&[named("missing")]).is_err());
        assert!(bind_arguments(&params,&defaults,&[named("b")]).is_err());
    }
}
