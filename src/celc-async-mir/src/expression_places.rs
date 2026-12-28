use super::*;
pub(super) fn mutator(name:&str)->bool{matches!(name,"vec_push"|"vec_insert"|"vec_reserve"|"vec_clear"|"vec_pop"|"vec_remove"|"vec_extend"|"vec_truncate"|"vec_reverse"|"vec_swap"|"str_push"|"str_insert"|"str_remove_range"|"str_replace_range"|"str_truncate"|"str_clear"|"map_put"|"map_remove"|"map_clear"|"binary_push"|"binary_extend"|"binary_clear")}
pub(super) fn root(place:&Expr)->Result<&str>{match bare(place){Expr::Variable(name)=>Ok(name),Expr::Field{base,..}|Expr::Index{base,..}=>root(base),_=>fail("mutation needs a stable local, field or indexed place")}}
fn stmt_writes(statement:&Statement,target:&str)->bool{
 expressions(statement).into_iter().any(|e|writes(e,target))
 ||bodies(statement).into_iter().any(|s|stmt_writes(s,target))
}
fn writes(expr:&Expr,target:&str)->bool{match bare(expr){
 Expr::Binary{operator,left,..}if matches!(operator.as_str(),"="|"+="|"-="|"*="|"/="|"%=")&&root(left).is_ok_and(|name|name==target)=>true,
 Expr::Call{callee,arguments}if matches!(bare(callee),Expr::Variable(name)if mutator(name))&&arguments.first().is_some_and(|place|root(place).is_ok_and(|name|name==target))=>true,
 Expr::Case{scrutinee,arms}=>writes(scrutinee,target)||arms.iter().any(|arm|arm.body.iter().any(|s|stmt_writes(s,target))),
 Expr::Try(t)=>t.body.iter().any(|s|stmt_writes(s,target))
  ||t.of_matcher.as_ref().is_some_and(|(_,e)|writes(e,target))
  ||t.catch_matcher.as_ref().is_some_and(|(_,_,e)|writes(e,target))
  ||t.after_body.iter().any(|s|stmt_writes(s,target)),
 _=>children(expr).into_iter().any(|value|writes(value,target)),
}}
pub(super) fn validate(place:&Expr,values:&[Expr])->Result<()>{let name=root(place)?;if children(place).into_iter().any(|e|writes(e,name))||values.iter().any(|e|writes(e,name)){return fail("suspending mutation cannot also mutate its root inside bounds or arguments");}Ok(())}
