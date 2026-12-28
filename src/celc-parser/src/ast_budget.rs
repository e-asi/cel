//! Iterative AST budget shared by parsing, linking and typed lowering.
//! Counts nodes before recursive compiler passes, not just source tokens.
//! The explicit stack is bounded by the same budget.
use super::*;

// Keep large generated constant configuration modules (100k clauses) valid.
pub const MAX_AST_NODES:usize=32_000_000;
pub const MAX_AST_DEPTH:usize=1024;
pub const MAX_DEFER_CLONED_NODES:usize=250_000;
pub const MAX_PATTERN_CLONED_NODES:usize=250_000;
pub const MAX_SOURCE_TOKENS:usize=celc_lexer::MAX_SOURCE_TOKENS;
pub const MAX_AST_BYTES:usize=2*1024*1024*1024;

#[derive(Clone,Copy)]
enum Node<'a>{
    Stmt(&'a Statement),Expr(&'a Expr),Ty(&'a Type),Arm(&'a MatchArm),
}

struct Budget<'a>{stack:Vec<(Node<'a>,usize)>,count:usize,bytes:usize}
impl<'a> Budget<'a>{
    fn new()->Self{Self{stack:Vec::new(),count:0,bytes:0}}
    fn push(&mut self,n:Node<'a>,depth:usize)->Result<(),Diagnostic>{
        if depth>MAX_AST_DEPTH{return Err(Diagnostic{span:0..0,message:format!("AST nesting exceeds {MAX_AST_DEPTH}")});}
        if self.count>=MAX_AST_NODES{return Err(Diagnostic{span:0..0,message:format!("AST exceeds {MAX_AST_NODES} nodes")});}
        let bytes=match n{
            Node::Ty(t)=>std::mem::size_of::<Type>()+t.name.len(),
            Node::Arm(a)=>std::mem::size_of::<MatchArm>()+match &a.pattern{
                Pattern::Atom(name)=>name.len(),
                Pattern::Variant{name,binding}=>name.len()+binding.as_ref().map_or(0,String::len),
                _=>0,
            },
            Node::Stmt(s)=>std::mem::size_of::<Statement>()+match s{Statement::Let{name,..}|Statement::For{name,..}=>name.len(),_=>0},
            Node::Expr(e)=>std::mem::size_of::<Expr>()+match e{
                Expr::String(s)|Expr::Atom(s)|Expr::Float(s)|Expr::Variable(s)=>s.len(),
                Expr::Record{name,fields}=>name.len()+fields.iter().map(|(name,_)|name.len()).sum::<usize>(),
                Expr::Field{name,..}=>name.len(),
                Expr::Unary{operator,..}|Expr::Binary{operator,..}=>operator.len(),_=>0,
            },
        };
        self.bytes=self.bytes.saturating_add(bytes);
        if self.bytes>MAX_AST_BYTES{return Err(Diagnostic{span:0..0,message:"AST byte budget exceeded".into()});}
        self.count+=1;
        self.stack.push((n,depth));
        Ok(())
    }
    fn body(&mut self,b:&'a [Statement],d:usize)->Result<(),Diagnostic>{
        for s in b.iter().rev(){self.push(Node::Stmt(s),d)?;} Ok(())
    }
    fn function(&mut self,f:&'a Function)->Result<(),Diagnostic>{
        for p in &f.params{self.push(Node::Ty(&p.ty),1)?;}
        if let Some(t)=&f.output{self.push(Node::Ty(t),1)?;}
        for p in &f.where_clause{self.push(Node::Ty(&p.ty),1)?;}
        self.body(&f.body,1)
    }
    fn drain(&mut self)->Result<(),Diagnostic>{
        while let Some((node,depth))=self.stack.pop(){
            let d=depth+1;
            match node{
                Node::Ty(t)=>for arg in &t.arguments{self.push(Node::Ty(arg),d)?;},
                Node::Arm(a)=>self.body(&a.body,d)?,
                Node::Stmt(s)=>match s{
                    Statement::Let{ty,value,..}=>{
                        if let Some(t)=ty{self.push(Node::Ty(t),d)?;}
                        self.push(Node::Expr(value),d)?;
                    }
                    Statement::Return(Some(e))|Statement::Expr(e)=>self.push(Node::Expr(e),d)?,
                    Statement::Return(None)|Statement::Break|Statement::Continue=>{},
                    Statement::Block(b)=>self.body(b,d)?,
                    Statement::Match{scrutinee,arms}=>{
                        self.push(Node::Expr(scrutinee),d)?;
                        for a in arms{self.push(Node::Arm(a),d)?;}
                    }
                    Statement::If{condition,then_body,else_body}=>{
                        self.push(Node::Expr(condition),d)?;
                        self.body(then_body,d)?;self.body(else_body,d)?;
                    }
                    Statement::While{condition,body}|Statement::For{iterable:condition,body,..}=>{
                        self.push(Node::Expr(condition),d)?;self.body(body,d)?;
                    }
                },
                Node::Expr(e)=>match e{
                    Expr::Integer(_)|Expr::UnsignedInteger(_)|Expr::WideInteger(_)
                    |Expr::Float(_)|Expr::Boolean(_)|Expr::String(_)|Expr::Atom(_)
                    |Expr::Char(_)|Expr::Variable(_)=>{},
                    Expr::Typed{ty,expression}=>{
                        self.push(Node::Ty(ty),d)?;self.push(Node::Expr(expression),d)?;
                    }
                    Expr::Case{scrutinee,arms}=>{
                        self.push(Node::Expr(scrutinee),d)?;
                        for arm in arms{self.push(Node::Arm(arm),d)?;}
                    }
                    Expr::Try(t)=>{
                        self.body(&t.body,d)?;
                        if let Some((_,e))=&t.of_matcher{self.push(Node::Expr(e),d)?;}
                        if let Some((_,_,e))=&t.catch_matcher{self.push(Node::Expr(e),d)?;}
                        self.body(&t.after_body,d)?;
                    }
                    Expr::Group(e)|Expr::Unary{operand:e,..}|Expr::Field{base:e,..}=>self.push(Node::Expr(e),d)?,
                    Expr::Binary{left,right,..}|Expr::Index{base:left,index:right}=>{
                        self.push(Node::Expr(left),d)?;self.push(Node::Expr(right),d)?;
                    }
                    Expr::Call{callee,arguments}=>{
                        self.push(Node::Expr(callee),d)?;
                        for e in arguments{self.push(Node::Expr(e),d)?;}
                    }
                    Expr::Record{fields,..}=>for (_,v) in fields{self.push(Node::Expr(v),d)?;},
                    Expr::Array(v)|Expr::BinaryLiteral(v)=>for e in v{self.push(Node::Expr(e),d)?;},
                    Expr::MapLiteral(v)=>for (k,v) in v{self.push(Node::Expr(k),d)?;self.push(Node::Expr(v),d)?;},
                    Expr::Slice{base,start,end}=>{
                        self.push(Node::Expr(base),d)?;
                        for e in start.iter().chain(end){self.push(Node::Expr(e),d)?;}
                    }
                    Expr::Comprehension{output,qualifiers}=>{
                        match output{
                            ComprehensionOutput::List(e)=>self.push(Node::Expr(e),d)?,
                            ComprehensionOutput::Map{key,value}=>{
                                self.push(Node::Expr(key),d)?;self.push(Node::Expr(value),d)?;
                            }
                            ComprehensionOutput::Binary(v)=>for e in v{self.push(Node::Expr(e),d)?;},
                        }
                        for q in qualifiers{
                            let e=match q{
                                Qualifier::Generate{iterable,..}|Qualifier::MapGenerate{iterable,..}
                                |Qualifier::BinaryGenerate{iterable,..}=>iterable,
                                Qualifier::Filter(e)=>e,
                            };
                            self.push(Node::Expr(e),d)?;
                        }
                    }
                },
            }
        }
        Ok(())
    }
}

pub(super) fn check_parts(items:&[Item],types:&[TypeDecl],traits:&[TraitDecl],impls:&[ImplDecl],aliases:&[TypeAlias])->Result<(),Diagnostic>{
    let mut b=Budget::new();
    for ty in types{
        match ty{
            TypeDecl::Struct(s)=>{
                for f in &s.fields{b.push(Node::Ty(&f.ty),1)?;}
                for p in &s.where_clause{b.push(Node::Ty(&p.ty),1)?;}
            }
            TypeDecl::Enum(e)=>{
                for v in &e.variants{if let Some(t)=&v.payload{b.push(Node::Ty(t),1)?;}}
                for p in &e.where_clause{b.push(Node::Ty(&p.ty),1)?;}
            }
        }
    }
    for alias in aliases{b.push(Node::Ty(&alias.target),1)?;}
    for t in traits{
        for p in &t.where_clause{b.push(Node::Ty(&p.ty),1)?;}
        for m in &t.methods{b.function(&m.function)?;}
    }
    for imp in impls{
        b.push(Node::Ty(&imp.for_type),1)?;
        for t in &imp.associated_types{b.push(Node::Ty(&t.ty),1)?;}
        for p in &imp.where_clause{b.push(Node::Ty(&p.ty),1)?;}
        for m in &imp.methods{b.function(m)?;}
    }
    for item in items{
        match item{
            Item::Function(f)=>b.function(f)?,
            Item::Actor(a)=>{
                for p in &a.params{b.push(Node::Ty(&p.ty),1)?;}
                for p in &a.where_clause{b.push(Node::Ty(&p.ty),1)?;}
                for f in &a.state{b.push(Node::Ty(&f.ty),1)?;b.push(Node::Expr(&f.initial),1)?;}
                for h in &a.handlers{b.function(h)?;}
                for u in &a.upgrades{b.body(&u.body,1)?;}
            }
        }
        b.drain()?;
    }
    b.drain()
}

pub fn validate_program(program:&Program)->Result<(),Diagnostic>{
    check_parts(&program.items,&program.types,&program.traits,&program.impls,&program.aliases)
}
/// Account for large strings and identifier/type payloads in cloning passes.
pub(super) fn block_usage(body:&[Statement])->Result<(usize,usize),Diagnostic>{
    let mut b=Budget::new();b.body(body,1)?;b.drain()?;Ok((b.count,b.bytes))
}
pub(super) fn expr_usage(expr:&Expr)->Result<(usize,usize),Diagnostic>{
    let mut b=Budget::new();b.push(Node::Expr(expr),1)?;b.drain()?;Ok((b.count,b.bytes))
}
// One expansion unit covers at most 128 estimated AST bytes, or one
// node, whichever costs more. Thus the existing 250k-unit clone budgets
// also cap repeated string/type payloads at about 32 MB per pass.
fn expansion_cost((nodes,bytes):(usize,usize))->usize{nodes.max(bytes.div_ceil(128))}
pub(super) fn block_cost(body:&[Statement])->Result<usize,Diagnostic>{
    block_usage(body).map(expansion_cost)
}
pub(super) fn expr_cost(expr:&Expr)->Result<usize,Diagnostic>{expr_usage(expr).map(expansion_cost)}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]
    fn large_literal_cost_is_not_one_node(){
        let e=Expr::String("x".repeat(128*1024));
        assert!(expr_cost(&e).unwrap()>=1024);
    }
    #[test]
    fn empty_arms_are_included_in_budget(){
        let e=Expr::Case{scrutinee:Box::new(Expr::Integer(0)),arms:(0..100).map(|i|MatchArm{pattern:Pattern::Integer(i),body:vec![]}).collect()};
        assert!(expr_usage(&e).unwrap().0>=102);
    }
}
