use super::*;
use std::collections::HashMap;
mod bytes;
pub(crate) mod seg_spec;
use bytes::{BinaryCoverage, BinaryPattern};

pub const PREFIX: &str = "__cel_list_pattern";
/// Internal unary operators preserve the source integer type until typed MIR.
pub const PACK_WORD_BE: &str = "__cel_pack_word_be";
pub const PACK_WORD_LE: &str = "__cel_pack_word_le";
pub const TO_U64_BITS: &str = "__cel_to_u64_bits";
pub fn pack_word_endian(operator: &str) -> Option<bool> {
    match operator {
        PACK_WORD_BE => Some(false),
        PACK_WORD_LE => Some(true),
        _ => None,
    }
}
#[inline]
pub fn is_to_u64_bits(operator: &str) -> bool {
    operator == TO_U64_BITS
}

pub const MATCH_EQUAL: &str = "__cel_list_pattern_equal";
pub const MATCH_SHAPE: &str = "__cel_list_pattern_shape";
pub const MATCH_UNWRAP: &str = "__cel_list_pattern_unwrap";
pub const MATCH_INDEXED_ITEM: &str = "__cel_list_pattern_indexed_item";
pub const MATCH_INDEXED_TAIL: &str = "__cel_list_pattern_indexed_tail";
pub(super) const CASE_BIND: &str = "__cel_list_pattern_case_bind";
pub(super) const MATCH_BIND: &str = "__cel_list_pattern_bind";
pub const MATCH_SUBJECT: &str = "__cel_list_pattern_subject";
pub const VARIANT_PROBE: &str = "__cel_list_pattern_variant_probe";
pub const SCAN: &str = "__cel_list_pattern_scan";
pub const SEQUENCE_INPUT: &str = "__cel_list_pattern_input";
pub const SEQUENCE_LEN: &str = "__cel_list_pattern_length";
pub const SEQUENCE_ITEM: &str = "__cel_list_pattern_item";
pub const SEQUENCE_TAIL: &str = "__cel_list_pattern_rest";
pub const SEQUENCE_COVERAGE: &str = "__cel_list_pattern_coverage";
pub const SKIP_HELPER: &str = "skip_pattern_prefix";
pub const SCAN_HELPER: &str = "scan_pattern_prefix";
pub const CONSTRUCT: &str = "__cel_list_pattern_construct";
pub const MODULE: &str = "std.list";
pub const BUILD_HELPER: &str = "build_literal_link";
pub const LINKED_LIST: &str = "__cel_type_3_std_4_list_4_List";
pub const LINKED_BUILD: &str = "__cel_mod_3_std_4_list__build_literal_link";
pub const LINKED_SKIP: &str = "__cel_mod_3_std_4_list__skip_pattern_prefix";
pub const LINKED_SCAN: &str = "__cel_mod_3_std_4_list__scan_pattern_prefix";
pub const LINKED_IS_CONS: &str = "__cel_mod_3_std_4_list__pattern_is_cons";
pub const LINKED_HEAD: &str = "__cel_mod_3_std_4_list__pattern_head";
pub const LINKED_TAIL: &str = "__cel_mod_3_std_4_list__pattern_tail";

#[derive(Default)]
struct LengthCoverage {
    exact: HashSet<usize>,
    tail_from: Option<usize>,
}

impl LengthCoverage {
    fn covers(&self, length: usize) -> bool {
        self.exact.contains(&length) || self.tail_from.is_some_and(|start| length >= start)
    }
    fn covers_pattern(&self, list: &ListPattern) -> bool {
        if list.tail.is_some() {
            self.tail_from.is_some_and(|start| (list.heads.len()..start).all(|len| self.exact.contains(&len)))
        } else {
            self.covers(list.heads.len())
        }
    }
    fn add(&mut self, list: &ListPattern) {
        if list.tail.is_some() {
            self.tail_from = Some(self.tail_from.map_or(list.heads.len(), |start| start.min(list.heads.len())));
        } else {
            self.exact.insert(list.heads.len());
        }
    }
    fn complete(&self) -> bool {
        self.tail_from.is_some_and(|start| (0..start).all(|len| self.exact.contains(&len)))
    }
    fn coverage_call(&self, selector: Expr, subject: Expr) -> Expr {
        let mut args = Vec::with_capacity(3 + self.exact.len());
        args.push(selector);
        args.push(subject);
        args.push(Expr::UnsignedInteger(self.tail_from.map_or(u64::MAX, |n| n as u64)));
        let mut exact: Vec<usize> = self.exact.iter().copied().collect();
        exact.sort_unstable();
        for len in exact {
            args.push(Expr::UnsignedInteger(len as u64));
        }
        call(SEQUENCE_COVERAGE, args)
    }
}

pub fn indexed_pattern_type(source: &Type, tail: bool) -> Option<Type> {
    match (source.name.as_str(), tail) {
        ("Binary", true) | ("Vec" | "Slice", true) => Some(source.clone()),
        ("Binary", false) => Some(Type { name: "u64".into(), arguments: vec![] }),
        ("Array", true) => Some(Type { name: "Slice".into(), arguments: vec![source.arguments.first()?.clone()] }),
        ("Array" | "Vec" | "Slice", false) => source.arguments.first().cloned(),
        _ => None,
    }
}

pub fn unwrap_arguments(arguments: &[Expr]) -> Option<(&Expr, &str)> {
    match arguments {
        [value] => Some((value, "Some")),
        [value, Expr::String(variant)] => Some((value, variant)),
        _ => None,
    }
}

pub fn prepend(helper: &str, head: Expr, tail: Expr) -> Expr {
    call(helper, vec![head, tail])
}

fn call(name: &str, arguments: Vec<Expr>) -> Expr {
    Expr::Call { callee: Box::new(Expr::Variable(name.into())), arguments }
}

fn binding(name: String, value: Expr) -> Statement {
    Statement::Let { name, ty: None, value }
}

fn field(base: &str, name: String) -> Expr {
    Expr::Field { base: Box::new(Expr::Variable(base.into())), name }
}

fn binary(operator: &str, left: Expr, right: Expr) -> Expr {
    Expr::Binary { operator: operator.into(), left: Box::new(left), right: Box::new(right) }
}

fn head_at(heads: &str, index: usize) -> Expr {
    call(SEQUENCE_ITEM, vec![Expr::Variable(heads.into()), Expr::UnsignedInteger(index as u64)])
}

#[derive(Clone)]
pub(super) enum ListElement {
    Binding(String),
    Pinned(String),
    Literal(Pattern),
    IntegerRange{start:i128,end:i128,inclusive:bool,id:String},
    String(String),
    Char(char),
    Binary(BinaryPattern),
    Nested(ListPattern),
    Record(RecordPattern),
    Map(MapPattern),
    Variant(VariantPattern),
}

#[derive(Clone)]
pub(super) enum CasePattern {
    Ordinary(Pattern),
    List(ListPattern),
    Aggregate(ListElement),
}

#[derive(Clone)]
pub(super) struct CaseArm {
    pub(super) pattern: CasePattern,
    pub(super) guard: Option<Expr>,
    pub(super) body: Vec<Statement>,
}

pub(super) struct FunctionRow{
    pub(super) patterns:Vec<ListElement>,
    pub(super) aliases:Vec<Option<String>>,
    pub(super) guard:Option<Expr>,
    pub(super) body:Vec<Statement>,
}
impl FunctionRow{
    fn visit_names<'a>(&'a self,visit:&mut dyn FnMut(PatternName<'a>)){
        for (p,alias) in self.patterns.iter().zip(&self.aliases){p.visit_names(visit);if let Some(name)=alias{visit(PatternName::Bind(name));}}
    }
    fn collect<'a>(&'a self,params:&[String],capture:&mut Capture<'a>){
        capture.sizes=PatternSizes::collect(capture.phase(),|visit|self.visit_names(visit));
        for ((p,alias),param) in self.patterns.iter().zip(&self.aliases).zip(params){
            let subject=||call("clone",vec![Expr::Variable(param.clone())]);
            capture.member(p,subject());if let Some(name)=alias{capture.capture(name,subject());}
        }
    }
}

impl CaseArm {
    pub(super) fn is_catch_all(&self) -> bool {
        self.guard.is_none() && matches!(self.pattern, CasePattern::Ordinary(Pattern::Wildcard))
    }

    pub(super) fn is_exhaustive_single(&self) -> bool {
        if self.guard.is_some() {
            return false;
        }
        match &self.pattern {
            CasePattern::Ordinary(Pattern::Wildcard) => true,
            CasePattern::Aggregate(value) => {
                !value.constrained() && self.pattern.repeated().is_empty()
            }
            _ => false,
        }
    }

    pub(super) fn bind_reply(&mut self, name: String, reply: &str) {
        if let Some(guard) = self.guard.take() {
            self.guard = Some(scoped(vec![binding(name.clone(), call("clone", vec![Expr::Variable(reply.into())]))], guard));
        }
        self.body.insert(0, binding(name, Expr::Variable(reply.into())));
    }
}

#[derive(Clone)]
pub(super) struct RecordPattern { pub(super) name: String, pub(super) fields: Vec<(String, ListElement)>, pub(super) id: String }
#[derive(Clone)]
pub(super) struct MapPattern { entries: Vec<(Expr, ListElement)>, id: String }
#[derive(Clone)]
pub(super) struct VariantPattern { pub(super) name: String, payload: Option<Box<ListElement>>, id: String }

type VariantChoice<'a> = (usize, &'a VariantPattern, Option<&'a Expr>);

#[derive(Clone)]
struct VariantDispatch<'a> {
    choice: &'a Expr,
    unmatched: u64,
    fallback: bool,
    wildcards: &'a [(usize, &'a Expr)],
}

impl VariantDispatch<'_> {
    fn remaining(&self) -> Expr {
        binary("==", self.choice.clone(), Expr::UnsignedInteger(self.unmatched))
    }

    fn wildcard_guards(&self, body: &mut Vec<Statement>, next: &mut usize, before: usize) {
        while let Some(&(index, guard)) = self.wildcards.get(*next).filter(|(index, _)| *index < before) {
            select_arm(body, self.choice, binary("&&", self.remaining(), guard.clone()), index);
            *next += 1;
        }
    }
}

#[derive(Clone)]
pub(super) struct ListPattern {
    heads: Vec<ListElement>,
    tail: Option<String>,
    id: String,
}

#[derive(PartialEq, Eq, Hash)]
enum ElementTest<'a> {
    Literal(&'a Pattern),
    IntegerRange(i128,i128,bool),
    String(&'a str),
    Char(char),
    Binary { bytes: Vec<Option<u8>>, exact: bool },
    BinarySegmented(&'a str),
    List { length: usize, exact: bool, tests: Vec<(usize, ElementTest<'a>)> },
    Record(&'a str, Vec<(&'a str, Option<ElementTest<'a>>)>),
    Map(Vec<(String, Option<ElementTest<'a>>)>),
    Variant(&'a str, Option<Box<ElementTest<'a>>>),
}

impl ListElement {
    fn is_plain_tuple_member(&self) -> bool {
        match self {
            Self::Binding(_) => true,
            Self::Record(record) if record.name == TUPLE_TYPE =>
                record.fields.iter().all(|(_, pattern)| pattern.is_plain_tuple_member()),
            _ => false,
        }
    }

    fn constrained(&self) -> bool {
        match self {
            Self::Binding(_) => false,
            Self::Record(record) => record.fields.iter().any(|(_, value)| value.constrained()),
            Self::Map(map) => !map.entries.is_empty(),
            Self::Binary(binary) => binary.constrained(),
            _ => true,
        }
    }

    fn binds(&self) -> bool {
        match self {
            Self::Binding(name) => name != "_",
            Self::Nested(list) => list.binds(),
            Self::Record(record) => record.fields.iter().any(|(_, value)| value.binds()),
            Self::Map(map) => map.entries.iter().any(|(_, value)| value.binds()),
            Self::Variant(variant) => variant.payload.as_deref().is_some_and(Self::binds),
            Self::Binary(binary) => binary.binds(),
            Self::Pinned(_) | Self::Literal(_) | Self::IntegerRange{..} | Self::String(_) | Self::Char(_) => false,
        }
    }

    fn visit_names<'a>(&'a self, visit: &mut (impl FnMut(PatternName<'a>) + ?Sized)) {
        match self {
            Self::Binding(name) => visit(PatternName::Bind(name)),
            Self::Binary(binary) => binary.visit_names(visit),
            Self::Nested(list) => list.visit_names(visit),
            Self::Record(record) => for (_, value) in &record.fields { value.visit_names(visit); },
            Self::Map(map) => for (_, value) in &map.entries { value.visit_names(visit); },
            Self::Variant(variant) => {
                if let Some(value) = &variant.payload { value.visit_names(visit); }
            }
            _ => {}
        }
    }

    fn visit_bindings<'a>(&'a self, visit: &mut (impl FnMut(&'a str) + ?Sized)) {
        self.visit_names(&mut |event| if let PatternName::Bind(name) = event { visit(name); });
    }

    fn test_key(&self) -> Option<ElementTest<'_>> {
        Some(match self {
            Self::Binding(_) | Self::Pinned(_) => return None,
            Self::Literal(pattern) => ElementTest::Literal(pattern),
            Self::IntegerRange{start,end,inclusive,..}=>ElementTest::IntegerRange(*start,*end,*inclusive),
            Self::String(text) => ElementTest::String(text),
            Self::Char(character) => ElementTest::Char(*character),
            Self::Binary(binary) => binary.test_key(),
            Self::Nested(pattern) => pattern.test_key(),
            Self::Record(record) => ElementTest::Record(&record.name, record.fields.iter().map(|(field, value)|
                (field.as_str(), value.test_key())).collect()),
            Self::Map(map) => ElementTest::Map(map.entries.iter().map(|(key, value)|
                (format!("{key:?}"), value.test_key())).collect()),
            Self::Variant(variant) => ElementTest::Variant(&variant.name,
                variant.payload.as_deref().and_then(Self::test_key).map(Box::new)),
        })
    }

    fn probe(&self, subject: Expr) -> Expr {
        match self {
            Self::Binary(_) | Self::IntegerRange{..} | Self::String(_) | Self::Char(_) => subject,
            _ => call("clone", vec![subject]),
        }
    }

    fn subject(&self, value: Expr) -> Expr {
        if let Expr::Group(inner) = value {
            return Expr::Group(Box::new(self.subject(*inner)));
        }
        match (self, value) {
            (Self::Nested(list), value) => list.subject(value),
            (Self::Record(record), Expr::Record { name, fields }) if record.name == name => {
                let fields = fields.into_iter().map(|(name, value)| {
                    let value = match record.fields.iter().find(|(field, _)| *field == name) {
                        Some((_, pattern)) => pattern.subject(value),
                        None => value,
                    };
                    (name, value)
                }).collect();
                Expr::Record { name, fields }
            }
            (Self::Variant(variant), Expr::Call { callee, mut arguments })
                if matches!(callee.as_ref(), Expr::Variable(name) if *name == variant.name) && arguments.len() == 1 =>
            {
                if let Some(payload) = &variant.payload {
                    let value = arguments.pop().expect("one constructor argument");
                    arguments.push(payload.subject(value));
                }
                Expr::Call { callee, arguments }
            }
            (Self::Map(map), Expr::MapLiteral(entries)) => Expr::MapLiteral(entries.into_iter().map(|(key, value)| {
                let normalized = literal_key(key.clone());
                let value = match map.entries.iter().find(|(key, _)| Some(key) == normalized.as_ref()) {
                    Some((_, pattern)) => pattern.subject(value),
                    None => value,
                };
                (key, value)
            }).collect()),
            (_, value) => value,
        }
    }
}

impl ListPattern {
    fn subject(&self, value: Expr) -> Expr {
        match value {
            value @ Expr::Array(_) => call(SEQUENCE_INPUT, vec![value, Expr::UnsignedInteger(self.depth() as u64)]),
            Expr::Group(inner) => Expr::Group(Box::new(self.subject(*inner))),
            Expr::Call { callee, mut arguments } if matches!(callee.as_ref(), Expr::Variable(name) if name == SEQUENCE_INPUT) => {
                if let Some(Expr::UnsignedInteger(depth)) = arguments.get_mut(1) {
                    *depth = (*depth).max(self.depth() as u64);
                }
                Expr::Call { callee, arguments }
            }
            other => other,
        }
    }

    fn matches_length(&self, length: usize) -> bool {
        if self.tail.is_some() { length >= self.heads.len() } else { length == self.heads.len() }
    }

    fn constrained(&self) -> bool {
        self.heads.iter().any(|head| !matches!(head, ListElement::Binding(_)))
    }

    fn cutoff(&self) -> usize {
        self.heads.len() + usize::from(self.tail.is_none())
    }

    fn depth(&self) -> usize {
        1 + self.heads.iter().filter_map(|head| match head {
            ListElement::Nested(pattern) => Some(pattern.depth()),
            _ => None,
        }).max().unwrap_or(0)
    }

    fn binds(&self) -> bool {
        self.tail.as_ref().is_some_and(|name| name != "_") || self.heads.iter().any(ListElement::binds)
    }

    fn visit_names<'a>(&'a self, visit: &mut (impl FnMut(PatternName<'a>) + ?Sized)) {
        for head in &self.heads { head.visit_names(visit); }
        if let Some(tail) = &self.tail { visit(PatternName::Bind(tail)); }
    }

    fn test_key(&self) -> ElementTest<'_> {
        let tests = self.heads.iter().enumerate().filter_map(|(index, head)|
            head.test_key().map(|test| (index, test))).collect();
        ElementTest::List { length: self.heads.len(), exact: self.tail.is_none(), tests }
    }
}

impl CasePattern {
    /// Cost of cloning a parser pattern before its AST has been lowered.
    /// Charge owned names, literals, recursive members and binary segments.
    pub(super) fn clone_cost(&self)->Result<usize,Diagnostic>{
        fn literal_bytes(p:&Pattern)->usize{
            std::mem::size_of::<Pattern>()+match p{
                Pattern::Atom(name)=>name.len(),
                Pattern::Variant{name,binding}=>name.len()+binding.as_ref().map_or(0,String::len),
                _=>0,
            }
        }
        fn list_bytes(p:&ListPattern)->Result<usize,Diagnostic>{
            let mut bytes=std::mem::size_of::<ListPattern>()+p.id.len()+p.tail.as_ref().map_or(0,String::len);
            for e in &p.heads{bytes=bytes.saturating_add(element_bytes(e)?);}
            Ok(bytes)
        }
        fn element_bytes(e:&ListElement)->Result<usize,Diagnostic>{
            let extra=match e{
                ListElement::Binding(s)|ListElement::Pinned(s)|ListElement::String(s)=>s.len(),
                ListElement::IntegerRange{id,..}=>id.len(),
                ListElement::Literal(p)=>literal_bytes(p),
                ListElement::Char(_)=>0,
                ListElement::Binary(p)=>p.clone_bytes(),
                ListElement::Nested(p)=>list_bytes(p)?,
                ListElement::Record(p)=>{
                    let mut bytes=p.name.len()+p.id.len();
                    for (name,child) in &p.fields{bytes=bytes.saturating_add(name.len()).saturating_add(element_bytes(child)?);}
                    bytes
                }
                ListElement::Map(p)=>{
                    let mut bytes=p.id.len();
                    for (key,child) in &p.entries{
                        bytes=bytes.saturating_add(ast_budget::expr_usage(key)?.1).saturating_add(element_bytes(child)?);
                    }
                    bytes
                }
                ListElement::Variant(p)=>p.name.len()+p.id.len()+p.payload.as_deref().map(element_bytes).transpose()?.unwrap_or(0),
            };
            Ok(std::mem::size_of::<ListElement>().saturating_add(extra))
        }
        let bytes=match self{
            Self::Ordinary(p)=>literal_bytes(p),
            Self::List(p)=>list_bytes(p)?,
            Self::Aggregate(p)=>element_bytes(p)?,
        };
        Ok(bytes.div_ceil(128).max(1))
    }
    pub(super) fn shallow_head(&self)->Option<Pattern>{
        match self{
            Self::Ordinary(p)=>Some(p.clone()),
            Self::Aggregate(ListElement::Variant(v))=>v.shallow(),
            _=>None,
        }
    }
    pub(super) fn head_literal_type(&self)->Option<&'static str>{
        match self{
            Self::Aggregate(ListElement::String(_))=>Some("String"),
            Self::Aggregate(ListElement::Char(_))=>Some("char"),
            Self::Aggregate(ListElement::IntegerRange{start,end,..})=>Some(if *start>i128::from(i64::MAX)||*end>i128::from(i64::MAX){"u64"}else{"i64"}),
            _=>None,
        }
    }
    pub(super) fn head_element(self,binding:Option<&str>)->ListElement{
        match self{
            Self::Ordinary(Pattern::Wildcard)=>ListElement::Binding(binding.unwrap_or("_").to_owned()),
            Self::Ordinary(p)=>ListElement::Literal(p),
            Self::List(p)=>ListElement::Nested(p),
            Self::Aggregate(p)=>p,
        }
    }
    fn visit_bindings<'a>(&'a self, mut visit: impl FnMut(&'a str)) {
        match self {
            Self::List(list) => list.visit_names(&mut |event| if let PatternName::Bind(name) = event { visit(name); }),
            Self::Aggregate(value) => value.visit_bindings(&mut visit),
            Self::Ordinary(_) => {}
        }
    }

    pub(crate) fn collect_pinned_names(&self) -> Vec<String> {
        fn walk_el(el: &ListElement, out: &mut Vec<String>) {
            match el {
                ListElement::Pinned(name) => {
                    if !out.contains(name) { out.push(name.clone()); }
                }
                ListElement::Nested(list) => {
                    for h in &list.heads { walk_el(h, out); }
                }
                ListElement::Record(rec) => {
                    for (_, f) in &rec.fields { walk_el(f, out); }
                }
                ListElement::Map(map) => {
                    for (_, v) in &map.entries { walk_el(v, out); }
                }
                ListElement::Variant(v) => {
                    if let Some(p) = &v.payload { walk_el(p, out); }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        match self {
            Self::List(list) => for h in &list.heads { walk_el(h, &mut out); },
            Self::Aggregate(el) => walk_el(el, &mut out),
            Self::Ordinary(_) => {}
        }
        out
    }

    /// Or-pattern arms share a body, so they must introduce the same
    /// lexical names. Type equality is checked by typed lowering.
    pub(super) fn binding_names(&self, alias: Option<&str>) -> HashSet<String> {
        let mut names=HashSet::new();
        self.visit_bindings(|name|{if name!="_"{names.insert(name.to_owned());}});
        if let Self::Ordinary(Pattern::Variant{binding:Some(name),..})=self{
            if name!="_"{names.insert(name.clone());}
        }
        if let Some(name)=alias.filter(|name|*name!="_"){names.insert(name.to_owned());}
        names
    }

    fn repeated(&self) -> HashSet<&str> {
        Self::repeated_names(|visit| self.visit_bindings(visit))
    }

    fn repeated_names<'a>(visit: impl FnOnce(&mut dyn FnMut(&'a str))) -> HashSet<&'a str> {
        let mut seen = HashSet::new();
        let mut repeats = HashSet::new();
        visit(&mut |name| {
            if name != "_" && !seen.insert(name) { repeats.insert(name); }
        });
        repeats
    }

    fn repetition_key(&self) -> Vec<(usize, usize)> {
        let mut seen = HashMap::new();
        let mut repeats = Vec::new();
        let mut index = 0;
        self.visit_bindings(|name| {
            if name != "_" {
                let first = *seen.entry(name).or_insert(index);
                if first != index { repeats.push((first, index)); }
            }
            index += 1;
        });
        repeats
    }
}

fn literal_key(expr: Expr) -> Option<Expr> {
    match expr {
        Expr::Boolean(_) | Expr::Atom(_) | Expr::String(_) => Some(expr),
        Expr::Group(inner) => literal_key(*inner),
        _ => {
            let value = narrow::integer_literal(&expr)?;
            i64::try_from(value).map(Expr::Integer).ok()
                .or_else(|| u64::try_from(value).map(Expr::UnsignedInteger).ok())
        }
    }
}

fn scoped(mut body: Vec<Statement>, result: Expr) -> Expr {
    body.push(Statement::Expr(result));
    Expr::Case { scrutinee: Box::new(Expr::Boolean(true)), arms: vec![MatchArm { pattern: Pattern::Wildcard, body }] }
}

impl VariantPattern {
    fn shallow(&self) -> Option<Pattern> {
        let binding = match self.payload.as_deref() {
            None => None,
            Some(ListElement::Binding(name)) => Some(name.clone()),
            Some(_) => return None,
        };
        Some(Pattern::Variant { name: self.name.clone(), binding })
    }

    fn branch(&self, binding: String) -> Pattern {
        Pattern::Variant { name: self.name.clone(), binding: self.payload.as_ref().map(|_| binding) }
    }
}

impl Parser<'_> {
    pub(super) fn case_pattern(&mut self) -> Result<CasePattern, Diagnostic> {
        if self.at("[") { return self.parse_list_pattern(1).map(CasePattern::List); }
        if self.at("^") || self.starts_member_pattern() || self.starts_variant_pattern() || self.at("<<")
            || matches!(self.current().kind, Kind::String(_) | Kind::Char(_))
        {
            return self.list_element_pattern(0).map(CasePattern::Aggregate);
        }
        let literal=self.match_pattern()?;
        if self.at("..")||self.at("..="){
            return self.integer_range_pattern(literal).map(CasePattern::Aggregate);
        }
        Ok(CasePattern::Ordinary(literal))
    }

    /// Bounds are compile-time integer literals. Compare them as mathematical
    /// integers here, then let HIR check compatibility with the subject type.
    fn integer_range_pattern(&mut self, first: Pattern)->Result<ListElement,Diagnostic>{
        fn integer(p:Pattern)->Option<i128>{
            match p{Pattern::Integer(n)=>Some(i128::from(n)),Pattern::UnsignedInteger(n)=>Some(i128::from(n)),_=>None}
        }
        let Some(start)=integer(first)else{return self.fail("range pattern requires integer literal bounds");};
        let inclusive=self.eat("..=");
        if !inclusive{self.expect("..")?;}
        let last=self.match_pattern()?;
        let Some(end)=integer(last)else{return self.fail("range pattern requires integer literal bounds");};
        if start>end||(!inclusive&&start==end){
            return self.fail("empty or reversed integer range pattern");
        }
        if start<0&&end>i128::from(i64::MAX){
            return self.fail("range pattern bounds require a common supported integer type");
        }
        Ok(ListElement::IntegerRange{start,end,inclusive,id:self.binding_id()})
    }

    pub(super) fn receive_reply_pattern(&mut self) -> Result<(CasePattern, Option<String>), Diagnostic> {
        if matches!(&self.current().kind, Kind::Ident(name) if name != "_")
            && !self.starts_variant_pattern() && !self.starts_member_pattern()
        {
            return Ok((CasePattern::Ordinary(Pattern::Wildcard), Some(self.binding_name()?)));
        }
        Ok((self.case_pattern()?, None))
    }

    pub(super) fn starts_variant_pattern(&self) -> bool {
        matches!(&self.current().kind, Kind::Ident(name)
            if matches!(name.as_str(), "Some" | "None" | "Ok" | "Err")
            || self.tokens.get(self.pos + 1).is_some_and(|token| token.kind == Kind::Symbol("::")))
    }

    fn variant_pattern(&mut self, depth: usize) -> Result<VariantPattern, Diagnostic> {
        let id = self.binding_id();
        let name = self.qualified_name()?;
        let payload = if self.eat("(") {
            if self.eat(")") { None } else {
                let child = self.list_element_pattern(depth + 1)?;
                self.expect(")")?;
                Some(Box::new(child))
            }
        } else { None };
        if (matches!(name.as_str(), "Some" | "Ok" | "Err") && payload.is_none())
            || (name == "None" && payload.is_some())
        {
            return self.fail("Some/Ok/Err require one pattern; None requires none");
        }
        Ok(VariantPattern { name, payload, id })
    }

    pub(super) fn shallow_variant_pattern(&mut self) -> Result<Pattern, Diagnostic> {
        let variant = self.variant_pattern(0)?;
        variant.shallow().ok_or_else(|| Diagnostic {
            span: self.current().span.clone(),
            message: "receive error branch requires a single binding".into(),
        })
    }

    fn starts_pattern_literal(&self) -> bool {
        self.at("true") || self.at("false") || matches!(&self.current().kind,
            Kind::Integer(_) | Kind::UnsignedInteger(_) | Kind::TypedInteger { .. } | Kind::Atom(_) | Kind::Symbol("-"))
            || (matches!(&self.current().kind, Kind::Ident(name) if self.constants.contains_key(name))
                && !matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(Kind::Symbol("="))))
    }

    fn is_typed_binding_after_colon(tokens: &[Token]) -> bool {
        // `tokens` starts immediately after `Ident :`.
        // Distinguish `x: Type = expr` from `mod:func(...)` / `mod:CONST`.
        if matches!(
            (tokens.first().map(|t| &t.kind), tokens.get(1).map(|t| &t.kind)),
            (Some(Kind::Ident(_)), Some(Kind::Symbol("(")))
        ) {
            return false;
        }
        let mut depth = 0usize;
        for token in tokens {
            match token.kind {
                Kind::Symbol("<" | "(" | "[" | "{") => depth += 1,
                Kind::Symbol(">") | Kind::Symbol(")" | "]" | "}") => depth = depth.saturating_sub(1),
                Kind::Symbol(">=") if depth == 1 => return true,
                Kind::Symbol(">>") => depth = depth.saturating_sub(2),
                Kind::Symbol("=") if depth == 0 => return true,
                Kind::Symbol("," | ";" | ".") | Kind::Keyword("end") | Kind::Eof if depth == 0 => return false,
                _ => {}
            }
        }
        false
    }

    pub(super) fn starts_pattern_assignment(&self) -> bool {
        if let [Token { kind: Kind::Ident(_), .. }, Token { kind: Kind::Symbol("="), .. }, ..] =
            &self.tokens[self.pos..]
        {
            return true;
        }
        if let [Token { kind: Kind::Ident(_), .. }, Token { kind: Kind::Symbol(":"), .. }, rest @ ..] =
            &self.tokens[self.pos..]
        {
            return Self::is_typed_binding_after_colon(rest);
        }
        if !(self.at("^") || self.at("[") || self.at("<<") || self.starts_member_pattern() || self.starts_variant_pattern()
            || self.starts_pattern_literal() || matches!(self.current().kind, Kind::String(_) | Kind::Char(_)))
        {
            return false;
        }
        let mut tokens = &self.tokens[self.pos..];
        if self.at("#") || self.at("-") || self.at("^") { tokens = &tokens[1..]; }
        if !matches!(tokens.first().map(|token| &token.kind), Some(Kind::Symbol("{" | "[" | "<<"))) {
            tokens = &tokens[1..];
            while let [Token { kind: Kind::Symbol("::"), .. }, Token { kind: Kind::Ident(_), .. }, rest @ ..] = tokens {
                tokens = rest;
            }
            if matches!(tokens.first().map(|token| &token.kind), Some(Kind::Symbol(".." | "..="))) {
                tokens = &tokens[1..];
                if matches!(tokens.first().map(|token| &token.kind), Some(Kind::Symbol("-"))) {
                    tokens = &tokens[1..];
                }
                if matches!(tokens.first().map(|token| &token.kind), Some(Kind::Integer(_) | Kind::UnsignedInteger(_) | Kind::TypedInteger { .. })) {
                    tokens = &tokens[1..];
                } else {
                    return false;
                }
            }
        }
        let assignment = |index| matches!(tokens.get(index), Some(Token { kind: Kind::Symbol("=" | ":"), .. }));
        if !matches!(tokens.first().map(|token| &token.kind), Some(Kind::Symbol("{" | "[" | "(" | "<<"))) {
            return assignment(0);
        }
        let mut stack: Vec<&str> = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            match token.kind {
                Kind::Symbol(";") => return false,
                Kind::Symbol(open @ ("{" | "(" | "[" | "<<")) => stack.push(open),
                Kind::Symbol(close @ ("}" | ")" | "]" | ">>")) => {
                    let expected = match close {
                        "}" => "{",
                        ")" => "(",
                        "]" => "[",
                        ">>" => "<<",
                        _ => unreachable!(),
                    };
                    if stack.last().copied() == Some(expected) {
                        stack.pop();
                        if stack.is_empty() { return assignment(index + 1); }
                    }
                }
                _ => {}
            }
        }
        false
    }

    pub(super) fn pattern_bindings(&mut self) -> Result<Vec<Statement>, Diagnostic> {
        let id = self.binding_id();
        let pattern = self.list_element_pattern(0)?;
        let ty = if self.eat(":") { Some(self.ty()?) } else { None };
        self.expect("=")?;
        let value = pattern.subject(self.expression(0)?);
        let failure=if self.eat("else"){
            self.block_depth+=1;
            let result=self.arrow_body("end",BlockTail::Discard);
            self.block_depth-=1;
            let body=result?;
            if !Self::pattern_failure_exits(&body){
                return self.fail("pattern failure block must exit with return, break or continue");
            }
            Some(body)
        }else{None};
        if let ListElement::Binding(name) = &pattern {
            if failure.is_some(){return self.fail("else requires a refutable binding pattern");}
            if name != "_" {
                return Ok(vec![Statement::Let { name: name.clone(), ty, value: call(MATCH_BIND, vec![value]) }]);
            }
        }
        let temporary = format!("{TUPLE_BINDING_PREFIX}pattern_{id}");
        let mut pattern = pattern;
        let mut body = vec![Statement::Let {
            name: temporary.clone(), ty, value: call(MATCH_SUBJECT, vec![value]),
        }];
        hoist_dynamic_map_keys(&mut pattern, &mut body);
        let subject = || pattern.probe(Expr::Variable(temporary.clone()));
        let repeated = CasePattern::repeated_names(|visit| pattern.visit_bindings(visit));
        let mut capture = Capture::bindings();
        capture.assign = true;
        // Tuple field names encode their arity. Plain destructuring can
        // move those fields directly, including tuples larger than clone's limit.
        if let ListElement::Record(record) = &pattern {
            if repeated.is_empty() && pattern.is_plain_tuple_member() {
                if failure.is_some(){return self.fail("else requires a refutable binding pattern");}
                capture.tuple_fields(record, &temporary);
                body.extend(capture.body);
                return Ok(body);
            }
        }
        let test = test_element(&pattern, subject()).unwrap_or(Expr::Boolean(true));
        let condition = with_repeated(test, repeated, |capture| capture.element(&pattern, subject()));
        capture.element(&pattern, Expr::Variable(temporary));
        if let Some(failure)=failure{
            if condition==Expr::Boolean(true){return self.fail("else requires a refutable binding pattern");}
            // Test the entire pattern before publishing any binding. A
            // failed match reaches the exit block with the old environment.
            body.push(Statement::If{
                condition:Expr::Unary{operator:"!".into(),operand:Box::new(condition)},
                then_body:failure,
                else_body:Vec::new(),
            });
        }else if condition != Expr::Boolean(true) {
            body.push(Statement::If {
                condition: Expr::Unary { operator: "!".into(), operand: Box::new(condition) },
                then_body: vec![Statement::Expr(call("raise", vec![Expr::Atom("error".into()), Expr::Atom("badmatch".into())]))],
                else_body: Vec::new(),
            });
        }
        body.extend(capture.body);
        Ok(body)
    }

    fn pattern_failure_exits(body:&[Statement])->bool{
        body.iter().any(|statement|match statement{
            Statement::Return(_)|Statement::Break|Statement::Continue=>true,
            Statement::Block(body)=>Self::pattern_failure_exits(body),
            Statement::If{then_body,else_body,..}=>
                Self::pattern_failure_exits(then_body)&&Self::pattern_failure_exits(else_body),
            Statement::Match{arms,..}|Statement::Expr(Expr::Case{arms,..})=>
                !arms.is_empty()&&arms.iter().all(|a|Self::pattern_failure_exits(&a.body)),
            Statement::Expr(Expr::Call{callee,..}) if matches!(callee.as_ref(),Expr::Variable(n) if crate::is_diverging_exception_intrinsic(n))=>true,
            _=>false,
        })
    }

    pub(super) fn starts_member_pattern(&self) -> bool {
        if self.at("{") || self.at("#") { return true; }
        let mut rest = &self.tokens[self.pos..];
        while let [Token { kind: Kind::Ident(_), .. }, Token { kind: Kind::Symbol("::"), .. }, next @ ..] = rest {
            rest = next;
        }
        matches!(rest, [Token { kind: Kind::Ident(_), .. }, Token { kind: Kind::Symbol("{"), .. }, ..])
    }

    pub(super) fn list_element_pattern(&mut self, depth: usize) -> Result<ListElement, Diagnostic> {
        let _ = depth;
        if self.eat("^") {
            let name = self.name()?;
            if name == "_" {
                return self.fail("cannot pin wildcard `_`");
            }
            self.check_binding_name(&name)?;
            return Ok(ListElement::Pinned(name));
        }
        if self.at("[") {
            return self.parse_list_pattern(depth + 1).map(ListElement::Nested);
        }
        if self.at("<<") {
            return self.binary_pattern().map(ListElement::Binary);
        }
        match &self.current().kind {
            Kind::String(text) => {
                let value = ListElement::String(text.clone());
                self.advance();
                return Ok(value);
            }
            Kind::Char(character) => {
                let value = ListElement::Char(*character);
                self.advance();
                return Ok(value);
            }
            _ => {}
        }
        if self.eat("#") {
            let id = self.binding_id();
            self.expect("{")?;
            let mut entries = Vec::new();
            while !self.eat("}") {
                let raw = self.expression(3)?;
                let key = literal_key(raw.clone()).unwrap_or(raw);
                if !is_allowed_map_pattern_key(&key) {
                    return self.fail("Map pattern key must be a literal, constant, or bound variable; dynamic expressions are not allowed");
                }
                if entries.iter().any(|(old, _)| old == &key) { return self.fail("duplicate Map pattern key"); }
                self.expect(":=")?;
                entries.push((key, self.list_element_pattern(depth + 1)?));
                if !self.eat(",") { self.expect("}")?; break; }
            }
            return Ok(ListElement::Map(MapPattern { entries, id }));
        }
        if self.starts_member_pattern() {
            let id = self.binding_id();
            let tuple = self.at("{");
            let name = if tuple { TUPLE_TYPE.into() } else { self.qualified_name()? };
            self.expect("{")?;
            let mut fields = Vec::new();
            while !self.eat("}") {
                if tuple {
                    fields.push((String::new(), self.list_element_pattern(depth + 1)?));
                } else {
                    if self.eat("..") {
                        let _ = self.eat(",");
                        self.expect("}")?;
                        break;
                    }
                    let field = self.name()?;
                    if fields.iter().any(|(old, _)| old == &field) { return self.fail("duplicate struct pattern field"); }
                    let value = if self.eat(":") {
                        self.list_element_pattern(depth + 1)?
                    } else {
                        self.check_binding_name(&field)?;
                        ListElement::Binding(field.clone())
                    };
                    fields.push((field, value));
                }
                if !self.eat(",") { self.expect("}")?; break; }
            }
            if tuple {
                if fields.is_empty() { return self.fail("tuple pattern requires at least one field"); }
                let count = fields.len();
                for (index, (field, _)) in fields.iter_mut().enumerate() { *field = tuple_field(count,index); }
            }
            return Ok(ListElement::Record(RecordPattern { name, fields, id }));
        }
        if self.starts_variant_pattern() {
            return self.variant_pattern(depth).map(ListElement::Variant);
        }
        if self.starts_pattern_literal() {
            let literal=self.match_pattern()?;
            return if self.at("..")||self.at("..="){self.integer_range_pattern(literal)}else{Ok(ListElement::Literal(literal))};
        }
        self.binding_name().map(ListElement::Binding)
    }

    fn parse_list_pattern(&mut self, depth: usize) -> Result<ListPattern, Diagnostic> {
        let _ = depth;
        let id = self.binding_id();
        self.expect("[")?;
        if self.eat("]") {
            return Ok(ListPattern { heads: Vec::new(), tail: None, id });
        }
        let mut heads = vec![self.list_element_pattern(depth)?];
        while self.eat(",") {
            heads.push(self.list_element_pattern(depth)?);
        }
        let tail = if self.eat("|") {
            if self.at("[") {
                // Both prefixes match the same spine. Flatten them so that
                // length checks, bindings and reachability share one pattern.
                let suffix = self.parse_list_pattern(depth + 1)?;
                heads.extend(suffix.heads);
                suffix.tail
            } else {
                Some(self.binding_name()?)
            }
        } else {
            None
        };
        self.expect("]")?;
        Ok(ListPattern { heads, tail, id })
    }

    pub(super) fn extract_verified_pattern_bindings(
        &self,
        scrutinee: Expr,
        pattern: CasePattern,
        id: &str,
    ) -> Result<Vec<Statement>, Diagnostic> {
        match pattern {
            CasePattern::Ordinary(Pattern::Variant {
                name,
                binding: Some(b),
            }) if b != "_" => {
                let (_, short) = name.rsplit_once("::").unwrap_or(("", &name));
                Ok(vec![binding(
                    b,
                    call(MATCH_UNWRAP, vec![scrutinee, Expr::String(short.into())]),
                )])
            }
            CasePattern::Ordinary(_) => Ok(Vec::new()),
            CasePattern::Aggregate(element) => {
                if !element.binds() {
                    return Ok(Vec::new());
                }
                let temp = format!("{TUPLE_BINDING_PREFIX}verified_{id}");
                let mut body = vec![binding(
                    temp.clone(),
                    call(MATCH_SUBJECT, vec![element.subject(scrutinee)]),
                )];
                let mut cap = Capture::bindings();
                if let ListElement::Record(rec) = &element {
                    if element.is_plain_tuple_member() {
                        cap.tuple_fields(rec, &temp);
                        body.extend(cap.body);
                        return Ok(body);
                    }
                }
                cap.element(&element, Expr::Variable(temp));
                body.extend(cap.body);
                Ok(body)
            }
            CasePattern::List(list) => {
                if !list.binds() {
                    return Ok(Vec::new());
                }
                let scanned = format!("{PREFIX}_{id}_verified_seq");
                let mut body = vec![binding(
                    scanned.clone(),
                    call(
                        SCAN,
                        vec![
                            list.subject(scrutinee),
                            Expr::UnsignedInteger(list.heads.len() as u64),
                        ],
                    ),
                )];
                let mut cap = Capture::bindings();
                cap.list(&list, &scanned);
                body.extend(cap.body);
                Ok(body)
            }
        }
    }

    pub(super) fn lower_list_case(
        &self, scrutinee: Expr, arms: Vec<CaseArm>, id: &str,
    ) -> Result<Expr, Diagnostic> {
        let guarded = arms.iter().any(|arm| arm.guard.is_some());
        if arms.iter().any(|arm| matches!(&arm.pattern, CasePattern::Aggregate(ListElement::Variant(variant))
            if guarded || variant.shallow().is_none()))
            && arms.iter().all(|arm| matches!(&arm.pattern,
                CasePattern::Aggregate(ListElement::Variant(_)) | CasePattern::Ordinary(Pattern::Wildcard)))
        {
            return self.lower_variant_case(scrutinee, arms, id);
        }
        if arms.iter().any(|arm| matches!(&arm.pattern, CasePattern::Aggregate(value) if !matches!(value, ListElement::Variant(_)))) {
            return self.lower_member_case(scrutinee, arms, id);
        }
        if arms.iter().any(|arm| matches!(&arm.pattern, CasePattern::List(_))) {
            return self.lower_list_prefixes(scrutinee, arms, id);
        }
        if guarded {
            return self.lower_member_case(scrutinee, arms, id);
        }
        let arms = arms.into_iter().map(|arm| simple_arm(arm.pattern, arm.body)).collect();
        Ok(Expr::Case { scrutinee: Box::new(scrutinee), arms })
    }

    fn lower_variant_case(
        &self, scrutinee: Expr, mut arms: Vec<CaseArm>, id: &str,
    ) -> Result<Expr, Diagnostic> {
        let original = format!("{PREFIX}_{id}_value");
        let choice_name = format!("{PREFIX}_{id}_choice");
        let choice = Expr::Variable(choice_name.clone());
        let unmatched = arms.len() as u64;
        let mut variants = Vec::new();
        let mut wildcards = Vec::new();
        let mut fallback = false;
        let mut scrutinee = scrutinee;
        let mut selected = Vec::new();
        for (index, CaseArm { pattern, guard, body }) in arms.iter_mut().enumerate() {
            let mut captures = Capture::bindings();
            match &*pattern {
                CasePattern::Aggregate(value @ ListElement::Variant(variant)) => {
                    scrutinee = value.subject(scrutinee);
                    variants.push((index, variant, guard.as_ref()));
                    captures.element(value, call("clone", vec![Expr::Variable(original.clone())]));
                }
                CasePattern::Ordinary(Pattern::Wildcard) if guard.is_some() => {
                    wildcards.push((index, guard.as_ref().expect("guarded wildcard")));
                }
                CasePattern::Ordinary(Pattern::Wildcard) if index as u64 + 1 == unmatched => {
                    fallback = true;
                }
                _ => return self.fail("variant cases require variant patterns or a final wildcard"),
            }
            captures.body.append(body);
            selected.push(MatchArm {
                pattern: if index as u64 + 1 == unmatched { Pattern::Wildcard } else { Pattern::UnsignedInteger(index as u64) },
                body: captures.body,
            });
        }
        let body = vec![
            binding(original.clone(), call(MATCH_SUBJECT, vec![scrutinee])),
            binding(choice_name, Expr::UnsignedInteger(unmatched)),
            self.variant_dispatch(&variants, call("clone", vec![Expr::Variable(original)]),
                &VariantDispatch { choice: &choice, unmatched, fallback, wildcards: &wildcards })?,
        ];
        Ok(scoped(body, Expr::Case { scrutinee: Box::new(choice), arms: selected }))
    }

    fn variant_dispatch(
        &self, variants: &[VariantChoice<'_>], subject: Expr, dispatch: &VariantDispatch<'_>,
    ) -> Result<Statement, Diagnostic> {
        let mut groups: Vec<Vec<VariantChoice<'_>>> = Vec::new();
        for &(index, variant, guard) in variants {
            if let Some(group) = groups.iter_mut().find(|group| group[0].1.name == variant.name) {
                group.push((index, variant, guard));
            } else {
                groups.push(vec![(index, variant, guard)]);
            }
        }
        let mut arms = Vec::new();
        let mut complete_payloads = true;
        for group in groups {
            let first = group[0].1;
            let binding = format!("{PREFIX}_{}_variant", first.id);
            let payload = || call("clone", vec![Expr::Variable(binding.clone())]);
            let mut body = Vec::new();
            let mut complete = false;
            let mut bools = HashSet::new();
            let mut literals = HashSet::new();
            let mut binary_coverage = BinaryCoverage::default();
            let mut bracket_coverage = LengthCoverage::default();
            let mut wildcard_index = 0;
            for &(index, variant, guard) in &group {
                dispatch.wildcard_guards(&mut body, &mut wildcard_index, index);
                if complete { return self.fail(format!("case branch {} is unreachable", index + 1)); }
                if first.payload.is_some() != variant.payload.is_some() {
                    return self.fail(format!("inconsistent payload arity for {}", first.name));
                }
                let remaining = dispatch.remaining();
                let guarded = guard.is_some();
                let condition = if let Some(pattern) = &variant.payload {
                    let repeated = CasePattern::repeated_names(|visit| pattern.visit_bindings(visit));
                    complete = !guarded && !pattern.constrained() && repeated.is_empty();
                    if let ListElement::Literal(Pattern::Bool(value)) = pattern.as_ref() {
                        if bools.contains(value) { return self.fail(format!("case branch {} is unreachable", index + 1)); }
                        if !guarded { bools.insert(*value); }
                        complete = bools.len() == 2;
                    }
                    if matches!(pattern.as_ref(), ListElement::String(_) | ListElement::Char(_)) {
                        let key = pattern.test_key();
                        if literals.contains(&key) { return self.fail(format!("case branch {} is unreachable", index + 1)); }
                        if !guarded { literals.insert(key); }
                    }
                    if let ListElement::Binary(bytes) = pattern.as_ref() {
                        if !binary_coverage.add(bytes, guarded || !repeated.is_empty()) {
                            return self.fail(format!("case branch {} is unreachable", index + 1));
                        }
                        complete = binary_coverage.complete();
                    }
                    if let ListElement::Nested(list) = pattern.as_ref() {
                        if bracket_coverage.covers_pattern(list) {
                            return self.fail(format!("case branch {} is unreachable", index + 1));
                        }
                        if !guarded && !list.constrained() && repeated.is_empty() { bracket_coverage.add(list); }
                        complete = bracket_coverage.complete();
                    }
                    let subject = || pattern.probe(Expr::Variable(binding.clone()));
                    let test = test_element(pattern, subject()).unwrap_or(Expr::Boolean(true));
                    let condition = with_repeated(binary("&&", remaining, test), repeated,
                        |capture| capture.element(pattern, subject()));
                    with_guard(condition, guard, || {
                        let mut captures = Capture::bindings();
                        captures.element(pattern, subject());
                        captures.body
                    })
                } else {
                    complete = !guarded;
                    with_guard(remaining, guard, Vec::new)
                };
                select_arm(&mut body, dispatch.choice, condition, index);
            }
            dispatch.wildcard_guards(&mut body, &mut wildcard_index, usize::MAX);
            if !complete && !dispatch.fallback {
                if group.iter().all(|(_, variant, _)| matches!(variant.payload.as_deref(), Some(ListElement::Nested(_)))) {
                    // The concrete array length can finish proving coverage.
                    // The compiler replaces this arm with a wildcard only
                    // when every value of the typed payload is covered.
                    let selection = bracket_coverage.coverage_call(
                        Expr::UnsignedInteger(0), Expr::Variable(binding.clone()),
                    );
                    body.push(Statement::Match { scrutinee: selection, arms: vec![
                        MatchArm { pattern: Pattern::UnsignedInteger(0), body: Vec::new() },
                    ] });
                } else {
                    // The inner dispatch can prove coverage for a sum payload.
                    let nested = group.iter().map(|&(index, variant, guard)| match variant.payload.as_deref() {
                        Some(ListElement::Variant(child)) => Some((index, child, guard)),
                        _ => None,
                    }).collect::<Option<Vec<_>>>();
                    let Some(nested) = nested else {
                        return self.fail(format!("refutable payload patterns for {} require a covering branch or a final _", first.name));
                    };
                    body = vec![self.variant_dispatch(&nested, payload(), dispatch)?];
                }
            }
            complete_payloads &= complete;
            arms.push(MatchArm { pattern: first.branch(binding), body });
        }
        let subject = if dispatch.fallback {
            let mut body = Vec::new();
            let mut wildcard_index = 0;
            dispatch.wildcard_guards(&mut body, &mut wildcard_index, usize::MAX);
            arms.push(MatchArm { pattern: Pattern::Wildcard, body });
            if complete_payloads { subject } else { call(VARIANT_PROBE, vec![subject]) }
        } else { subject };
        Ok(Statement::Match { scrutinee: subject, arms })
    }

    /// Ordered row matching over independent parameters. Do not allocate a
    /// synthetic tuple (or impose its layout limit) for a function head.
    pub(super) fn lower_function_rows(&self,params:&[String],rows:Vec<FunctionRow>,id:&str)->Result<Expr,Diagnostic>{
        let choice=Expr::Variable(format!("{PREFIX}_{id}_choice"));
        let unmatched=rows.len() as u64;
        let mut body=vec![binding(format!("{PREFIX}_{id}_choice"),Expr::UnsignedInteger(unmatched))];
        let dispatch=if rows.len()>=7&&rows.last().is_some_and(|r|r.guard.is_none()&&r.patterns.iter().all(|p|!p.constrained())&&CasePattern::repeated_names(|visit|{for p in &r.patterns{p.visit_bindings(visit);}}).is_empty()){
            (0..params.len()).filter_map(|column|{
                let mut keys=HashSet::new();let mut domain:Option<u8>=None;
                for row in &rows[..rows.len()-1]{
                    let ListElement::Literal(key)=&row.patterns[column]else{return None;};
                    // Keep literal domains distinct; the backend's switch
                    // lowering will validate the exact parameter shape.
                    let kind=match key{Pattern::Integer(_)=>0u8,Pattern::UnsignedInteger(_)=>1u8,Pattern::Atom(_)=>2u8,_=>return None};
                    if domain.is_some_and(|previous|previous!=kind){return None;}domain=Some(kind);
                    keys.insert(key);
                }
                (keys.len()>=6).then_some((column,keys.len()))
            }).max_by_key(|(_,n)|*n).map(|(column,_)|column)
        }else{None};
        let mut grouped:Vec<MatchArm>=Vec::new();
        let mut group_index=HashMap::new();
        type DirectGroup = (Pattern, Vec<(Expr, Vec<Statement>)>, bool);
        let mut direct_groups: Vec<DirectGroup> = Vec::new();
        let mut default_direct_body:Option<Vec<Statement>>=None;
        let allow_direct_grouped=dispatch.is_some()&&rows.len()<=32;
        let mut selected=Vec::with_capacity(rows.len());
        let allow_direct=dispatch.is_none()&&rows.len()>=2&&rows.len()<=32;
        let mut direct_arms:Vec<(Expr,Vec<Statement>)>=Vec::new();
        let mut exhaustive=false;
        for (index,mut row) in rows.into_iter().enumerate(){
            let arm_body=std::mem::take(&mut row.body);
            if exhaustive{return self.fail(format!("function clause {} is unreachable",index+1));}
            let repeated=CasePattern::repeated_names(|visit|{
                for (pattern,alias) in row.patterns.iter().zip(&row.aliases){
                    pattern.visit_bindings(visit);
                    if let Some(name)=alias{visit(name);}
                }
            });
            let mut sizes=PatternSizes::collect("test",|visit|row.visit_names(visit));
            let mut tests=Vec::new();
            for (column,(pattern,param)) in row.patterns.iter().zip(params).enumerate(){
                if dispatch==Some(column)&&index+1<unmatched as usize{continue;}
                if let Some(test)=test_member(pattern,pattern.probe(Expr::Variable(param.clone())),&mut sizes){tests.push(test);}
            }
            // Balanced, left-to-right short-circuit conditions avoid deep
            // chains for wide heads. Never reorder potentially trapping tests.
            fn conjunction(tests:&mut [Expr])->Expr{
                match tests.len(){
                    0=>Expr::Boolean(true),
                    1=>std::mem::replace(&mut tests[0],Expr::Boolean(true)),
                    n=>{let (left,right)=tests.split_at_mut(n/2);binary("&&",conjunction(left),conjunction(right))}
                }
            }
            let base_cond=sizes.predicate(conjunction(&mut tests));
            exhaustive=row.guard.is_none()&&row.patterns.iter().all(|p|!p.constrained())&&repeated.is_empty();
            let raw_cond=with_repeated(base_cond,repeated,|capture|row.collect(params,capture));
            let mut captures=Capture::bindings();row.collect(params,&mut captures);
            let direct_cond=if allow_direct||allow_direct_grouped{
                Some(with_guard(raw_cond.clone(),row.guard.as_ref(),||captures.body.clone()))
            }else{None};
            let group_exhaustive=row.guard.is_none()&&raw_cond==Expr::Boolean(true);
            let remaining=binary("==",choice.clone(),Expr::UnsignedInteger(unmatched));
            let condition=if raw_cond==Expr::Boolean(true){remaining}else{binary("&&",remaining,raw_cond)};
            let condition=with_guard(condition,row.guard.as_ref(),||captures.body.clone());
            let mut group_slot=None;
            if let Some(column)=dispatch.filter(|_|index+1<unmatched as usize){
                let ListElement::Literal(key)=&row.patterns[column]else{unreachable!()};
                let group=*group_index.entry(key.clone()).or_insert_with(||{
                    let i=grouped.len();
                    grouped.push(MatchArm{pattern:key.clone(),body:Vec::new()});
                    if allow_direct_grouped{direct_groups.push((key.clone(),Vec::new(),false));}
                    i
                });
                group_slot=Some(group);
                select_arm(&mut grouped[group].body,&choice,condition,index);
            }else{
                if let Some(column)=dispatch{
                    grouped.push(MatchArm{pattern:Pattern::Wildcard,body:Vec::new()});
                    body.push(Statement::Match{scrutinee:Expr::Variable(params[column].clone()),arms:std::mem::take(&mut grouped)});
                }
                select_arm(&mut body,&choice,condition,index);
            }
            captures.body.extend(arm_body);
            if let Some(group)=group_slot{
                if allow_direct_grouped{
                    let dcond=direct_cond.clone().unwrap_or(Expr::Boolean(true));
                    if !direct_groups[group].2{
                        direct_groups[group].1.push((dcond,captures.body.clone()));
                        if group_exhaustive{direct_groups[group].2=true;}
                    }
                }
            }else if allow_direct_grouped&&index+1==unmatched as usize{
                default_direct_body=Some(captures.body.clone());
            }else if let Some(dcond)=direct_cond{
                direct_arms.push((dcond,captures.body.clone()));
            }
            selected.push(MatchArm{pattern:if exhaustive{Pattern::Wildcard}else{Pattern::UnsignedInteger(index as u64)},body:captures.body});
        }
        if let Some(column)=dispatch{
            if allow_direct_grouped&&!direct_groups.is_empty()&&direct_groups.iter().all(|(_,_,ex)|*ex){
                if let Some(def_body)=default_direct_body{
                    let mut arms=Vec::with_capacity(direct_groups.len()+1);
                    for (pat,mut sub_arms,_) in direct_groups{
                        let mut tail_body=sub_arms.pop().unwrap().1;
                        for (cond,then_body) in sub_arms.into_iter().rev(){
                            let expr=Expr::Case{
                                scrutinee:Box::new(cond),
                                arms:vec![
                                    MatchArm{pattern:Pattern::Bool(true),body:then_body},
                                    MatchArm{pattern:Pattern::Bool(false),body:tail_body},
                                ],
                            };
                            tail_body=vec![Statement::Expr(expr)];
                        }
                        arms.push(MatchArm{pattern:pat,body:tail_body});
                    }
                    arms.push(MatchArm{pattern:Pattern::Wildcard,body:def_body});
                    return Ok(Expr::Case{scrutinee:Box::new(Expr::Variable(params[column].clone())),arms});
                }
            }
        }
        if allow_direct&&exhaustive&&direct_arms.len()>=2{
            let mut tail_body=direct_arms.pop().unwrap().1;
            for (cond,then_body) in direct_arms.into_iter().rev(){
                let expr=Expr::Case{
                    scrutinee:Box::new(cond),
                    arms:vec![
                        MatchArm{pattern:Pattern::Bool(true),body:then_body},
                        MatchArm{pattern:Pattern::Bool(false),body:tail_body},
                    ],
                };
                tail_body=vec![Statement::Expr(expr)];
            }
            if let Some(Statement::Expr(root_expr))=tail_body.pop(){
                return Ok(root_expr);
            }
        }
        Ok(scoped(body,Expr::Case{scrutinee:Box::new(choice),arms:selected}))
    }

    fn lower_member_case(
        &self, scrutinee: Expr, mut arms: Vec<CaseArm>, id: &str,
    ) -> Result<Expr, Diagnostic> {
        let original = format!("{PREFIX}_{id}_value");
        let choice = Expr::Variable(format!("{PREFIX}_{id}_choice"));
        let unmatched = arms.len() as u64;
        let scrutinee = arms.iter().fold(scrutinee, |subject, arm| match &arm.pattern {
            CasePattern::Aggregate(pattern) => pattern.subject(subject),
            _ => subject,
        });
        let mut body = vec![
            binding(original.clone(), call(MATCH_SUBJECT, vec![scrutinee])),
            binding(format!("{PREFIX}_{id}_choice"), Expr::UnsignedInteger(unmatched)),
        ];
        enum DirectArm {
            Bool(Expr, Vec<Statement>),
            Variant {
                prefix: Vec<Statement>,
                scrutinee: Expr,
                pattern: Pattern,
                then_body: Vec<Statement>,
            },
        }
        fn is_plain_binding_or_record(el: &ListElement) -> bool {
            match el {
                ListElement::Binding(_) => true,
                ListElement::Record(rec) => rec.fields.iter().all(|(_, v)| is_plain_binding_or_record(v)),
                _ => false,
            }
        }
        fn try_direct_variant<'a>(
            value: &'a ListElement,
            initial_subject: Expr,
            arm_body: &[Statement],
        ) -> Option<DirectArm> {
            let mut prefix = Vec::new();
            let mut outer_fields: Vec<(String, Vec<(&'a str, &'a ListElement)>)> = Vec::new();
            let mut cur_el = value;
            let mut cur_subj = initial_subject;
            loop {
                match cur_el {
                    ListElement::Record(rec) => {
                        let mut target: Option<(&'a str, &'a ListElement)> = None;
                        let mut others: Vec<(&'a str, &'a ListElement)> = Vec::new();
                        for (fname, fpat) in &rec.fields {
                            if fpat.constrained() {
                                if target.is_some() { return None; }
                                target = Some((fname.as_str(), fpat));
                            } else {
                                if !is_plain_binding_or_record(fpat) { return None; }
                                others.push((fname.as_str(), fpat));
                            }
                        }
                        let (tname, tpat) = target?;
                        let rec_var = format!("{PREFIX}_{}_direct_rec", rec.id);
                        let shape = Expr::Record {
                            name: rec.name.clone(),
                            fields: rec.fields.iter().map(|(f, _)| (f.clone(), Expr::Boolean(true))).collect(),
                        };
                        prefix.push(binding(rec_var.clone(), call(MATCH_SHAPE, vec![cur_subj, shape])));
                        outer_fields.push((rec_var.clone(), others));
                        cur_subj = call("clone", vec![field(&rec_var, tname.into())]);
                        cur_el = tpat;
                    }
                    ListElement::Variant(variant) => {
                        if let Some(payload) = &variant.payload {
                            if !is_plain_binding_or_record(payload) { return None; }
                        }
                        let pvar = if variant.payload.as_deref().is_some_and(ListElement::binds) {
                            format!("{PREFIX}_{}_direct_payload", variant.id)
                        } else {
                            "_".into()
                        };
                        let mut cap = Capture::bindings();
                        for (rec_var, others) in outer_fields {
                            for (fname, fpat) in others {
                                cap.member(fpat, call("clone", vec![field(&rec_var, fname.into())]));
                            }
                        }
                        if let Some(payload) = &variant.payload {
                            if payload.binds() {
                                cap.member(payload, Expr::Variable(pvar.clone()));
                            }
                        }
                        cap.body.extend(arm_body.iter().cloned());
                        return Some(DirectArm::Variant {
                            prefix,
                            scrutinee: cur_subj,
                            pattern: variant.branch(pvar),
                            then_body: cap.body,
                        });
                    }
                    _ => return None,
                }
            }
        }
        fn map_key_id(expr: &Expr) -> Option<String> {
            match expr {
                Expr::Atom(s) => Some(format!("a:{s}")),
                Expr::Integer(n) => Some(format!("i:{n}")),
                Expr::UnsignedInteger(n) => Some(format!("u:{n}")),
                Expr::String(s) => Some(format!("s:{s}")),
                Expr::Char(c) => Some(format!("c:{}", *c as u32)),
                Expr::Boolean(b) => Some(format!("b:{b}")),
                _ => None,
            }
        }
        let mut selected = Vec::new();
        let mut direct_arms: Vec<DirectArm> = Vec::new();
        let has_dynamic_map_keys = arms.iter().any(|arm| {
            fn has_dyn(el: &ListElement) -> bool {
                match el {
                    ListElement::Map(m) => m.entries.iter().any(|(k, p)| !is_pure_map_key(k) || has_dyn(p)),
                    ListElement::Nested(l) => l.heads.iter().any(has_dyn),
                    ListElement::Record(r) => r.fields.iter().any(|(_, p)| has_dyn(p)),
                    ListElement::Variant(v) => v.payload.as_deref().is_some_and(has_dyn),
                    _ => false,
                }
            }
            matches!(&arm.pattern, CasePattern::Aggregate(el) if has_dyn(el))
        });
        let allow_direct = has_dynamic_map_keys || (arms.len() >= 2 && arms.len() <= 32);
        let mut map_prefix: Vec<Statement> = Vec::new();
        let mut map_cache: HashMap<String, String> = HashMap::new();
        let mut map_checked_var: Option<String> = None;
        if allow_direct
            && arms.iter().any(|a| matches!(a.pattern, CasePattern::Aggregate(ListElement::Map(_))))
            && arms.iter().all(|a| matches!(
                a.pattern,
                CasePattern::Aggregate(ListElement::Map(_)) | CasePattern::Ordinary(Pattern::Wildcard)
            ))
            && arms.iter().any(|a| matches!(a.pattern, CasePattern::Ordinary(Pattern::Wildcard)) && a.guard.is_none())
        {
            let mut key_counts: HashMap<String, (usize, Expr)> = HashMap::new();
            let mut key_order: Vec<String> = Vec::new();
            for arm in &arms {
                if let CasePattern::Aggregate(ListElement::Map(map)) = &arm.pattern {
                    for (key, _) in &map.entries {
                        if let Some(kid) = map_key_id(key) {
                            let entry = key_counts.entry(kid.clone()).or_insert_with(|| {
                                key_order.push(kid.clone());
                                (0, key.clone())
                            });
                            entry.0 += 1;
                        }
                    }
                }
            }
            let hoisted: Vec<(String, Expr)> = key_order
                .into_iter()
                .filter_map(|kid| {
                    let (count, expr) = key_counts.remove(&kid)?;
                    (count >= 2).then_some((kid, expr))
                })
                .take(8)
                .collect();
            if !hoisted.is_empty() {
                let checked = format!("{PREFIX}_{id}_map_checked");
                map_prefix.push(binding(
                    checked.clone(),
                    call(MATCH_SHAPE, vec![Expr::Variable(original.clone()), Expr::String("Map".into())]),
                ));
                for (kidx, (kid, key_expr)) in hoisted.into_iter().enumerate() {
                    let kvar = format!("{PREFIX}_{id}_map_k{kidx}");
                    map_prefix.push(binding(kvar.clone(), map_value(&key_expr, &checked)));
                    map_cache.insert(kid, kvar);
                }
                map_checked_var = Some(checked);
            }
        }
        let mut exhaustive = false;
        let mut binary_coverage = BinaryCoverage::default();
        let mut distinct = HashSet::new();
        let mut scalar_patterns = HashSet::new();
        let mut arm_prefixes: Vec<Vec<Statement>> = Vec::with_capacity(arms.len());
        for (index, CaseArm { pattern, guard, body: arm_body }) in arms.iter_mut().enumerate() {
            if exhaustive { return self.fail(format!("case branch {} is unreachable", index + 1)); }
            let mut arm_prefix = Vec::new();
            if let CasePattern::Aggregate(value) = pattern {
                hoist_dynamic_map_keys(value, &mut arm_prefix);
            }
            let repeated = pattern.repeated();
            let no_repeated = repeated.is_empty();
            let remaining = binary("==", choice.clone(), Expr::UnsignedInteger(unmatched));
            let mut captures = Capture::bindings();
            let raw_condition = match &*pattern {
                CasePattern::Ordinary(Pattern::Wildcard) => { exhaustive = guard.is_none(); Expr::Boolean(true) }
                CasePattern::Ordinary(literal) => {
                    if scalar_patterns.contains(literal) { return self.fail(format!("case branch {} is unreachable", index + 1)); }
                    if guard.is_none() { scalar_patterns.insert(literal.clone()); }
                    exhaustive = scalar_patterns.contains(&Pattern::Bool(true))
                        && scalar_patterns.contains(&Pattern::Bool(false));
                    variant_check(Expr::Variable(original.clone()), literal.clone(),
                        Expr::Boolean(true), Expr::Boolean(false))
                }
                CasePattern::Aggregate(value) => {
                    if matches!(value, ListElement::Binary(_) | ListElement::IntegerRange{..} | ListElement::String(_) | ListElement::Char(_)) {
                        let key = (value.test_key(), pattern.repetition_key());
                        if distinct.contains(&key) { return self.fail(format!("case branch {} is unreachable", index + 1)); }
                        if guard.is_none() { distinct.insert(key); }
                    }
                    exhaustive = guard.is_none() && !value.constrained() && repeated.is_empty();
                    if let ListElement::Binary(bytes) = value {
                        if !binary_coverage.add(bytes, guard.is_some() || !repeated.is_empty()) {
                            return self.fail(format!("case branch {} is unreachable", index + 1));
                        }
                        exhaustive = binary_coverage.complete();
                    }
                    if let (ListElement::Map(map), Some(checked_map)) = (value, map_checked_var.as_deref()) {
                        let mut sizes = PatternSizes::collect("test", |visit| value.visit_names(visit));
                        let mut test = Expr::Boolean(true);
                        for (eidx, (key, pat)) in map.entries.iter().enumerate() {
                            let opt_expr = map_key_id(key)
                                .and_then(|kid| map_cache.get(&kid))
                                .map(|v| call("clone", vec![Expr::Variable(v.clone())]))
                                .unwrap_or_else(|| map_value(key, checked_map));
                            let payload = format!("{PREFIX}_{}_map_value_{eidx}", map.id);
                            let entry_test = if let Some(inner) = test_member(pat, Expr::Variable(payload.clone()), &mut sizes) {
                                Expr::Case {
                                    scrutinee: Box::new(opt_expr),
                                    arms: vec![
                                        MatchArm {
                                            pattern: Pattern::Variant { name: "Some".into(), binding: Some(payload) },
                                            body: vec![Statement::Expr(inner)],
                                        },
                                        MatchArm {
                                            pattern: Pattern::Variant { name: "None".into(), binding: None },
                                            body: vec![Statement::Expr(Expr::Boolean(false))],
                                        },
                                    ],
                                }
                            } else if map_key_id(key).and_then(|kid| map_cache.get(&kid)).is_some() {
                                Expr::Case {
                                    scrutinee: Box::new(opt_expr),
                                    arms: vec![
                                        MatchArm {
                                            pattern: Pattern::Variant { name: "Some".into(), binding: Some("_".into()) },
                                            body: vec![Statement::Expr(Expr::Boolean(true))],
                                        },
                                        MatchArm {
                                            pattern: Pattern::Variant { name: "None".into(), binding: None },
                                            body: vec![Statement::Expr(Expr::Boolean(false))],
                                        },
                                    ],
                                }
                            } else {
                                call("map_has", vec![Expr::Variable(checked_map.to_owned()), key.clone()])
                            };
                            test = if test == Expr::Boolean(true) { entry_test } else { binary("&&", test, entry_test) };
                        }
                        let test = sizes.predicate(test);
                        let cond = with_repeated(test, repeated, |cap| {
                            for (key, pat) in &map.entries {
                                if cap.repeated.is_some() || pat.binds() {
                                    let opt_expr = map_key_id(key)
                                        .and_then(|kid| map_cache.get(&kid))
                                        .map(|v| call("clone", vec![Expr::Variable(v.clone())]))
                                        .unwrap_or_else(|| map_value(key, checked_map));
                                    cap.member(pat, call(MATCH_UNWRAP, vec![opt_expr]));
                                }
                            }
                        });
                        for (key, pat) in &map.entries {
                            if pat.binds() {
                                let opt_expr = map_key_id(key)
                                    .and_then(|kid| map_cache.get(&kid))
                                    .map(|v| call("clone", vec![Expr::Variable(v.clone())]))
                                    .unwrap_or_else(|| map_value(key, checked_map));
                                captures.member(pat, call(MATCH_UNWRAP, vec![opt_expr]));
                            }
                        }
                        cond
                    } else {
                        let subject = value.probe(Expr::Variable(original.clone()));
                        let test = test_element(value, subject.clone()).expect("aggregate test");
                        let cond = with_repeated(test, repeated, |capture| capture.element(value, subject.clone()));
                        captures.element(value, subject);
                        cond
                    }
                }
                _ => return self.fail("case requires patterns of the same subject type or a wildcard"),
            };
            let direct_variant = if allow_direct && guard.is_none() && no_repeated && !exhaustive {
                if let CasePattern::Aggregate(value) = &*pattern {
                    let subj = value.probe(Expr::Variable(original.clone()));
                    try_direct_variant(value, subj, arm_body)
                } else {
                    None
                }
            } else {
                None
            };
            let direct_cond = if allow_direct && direct_variant.is_none() {
                Some(with_guard(raw_condition.clone(), guard.as_ref(), || captures.body.clone()))
            } else {
                None
            };
            let condition = if raw_condition == Expr::Boolean(true) {
                remaining
            } else {
                binary("&&", remaining, raw_condition)
            };
            let condition = with_guard(condition, guard.as_ref(), || captures.body.clone());
            select_arm(&mut body, &choice, condition, index);
            captures.body.append(arm_body);
            arm_prefixes.push(arm_prefix);
            if let Some(dv) = direct_variant {
                direct_arms.push(dv);
            } else if let Some(dcond) = direct_cond {
                direct_arms.push(DirectArm::Bool(dcond, captures.body.clone()));
            }
            selected.push(MatchArm {
                pattern: if exhaustive { Pattern::Wildcard } else { Pattern::UnsignedInteger(index as u64) },
                body: captures.body,
            });
        }
        if allow_direct && (has_dynamic_map_keys || (exhaustive && direct_arms.len() >= 2)) && !direct_arms.is_empty() {
            let mut tail_body = if exhaustive {
                let last_prefix = arm_prefixes.pop().unwrap_or_default();
                let mut last_body = match direct_arms.pop().unwrap() {
                    DirectArm::Bool(_, b) | DirectArm::Variant { then_body: b, .. } => b,
                };
                if !last_prefix.is_empty() {
                    let mut combined = last_prefix;
                    combined.append(&mut last_body);
                    last_body = combined;
                }
                last_body
            } else {
                vec![Statement::Expr(Expr::Case {
                    scrutinee: Box::new(Expr::UnsignedInteger(unmatched)),
                    arms: vec![MatchArm { pattern: Pattern::UnsignedInteger(0), body: Vec::new() }],
                })]
            };
            for (arm, arm_prefix) in direct_arms.into_iter().zip(arm_prefixes).rev() {
                let expr = match arm {
                    DirectArm::Bool(cond, then_body) => {
                        let case_expr = Expr::Case {
                            scrutinee: Box::new(cond),
                            arms: vec![
                                MatchArm { pattern: Pattern::Bool(true), body: then_body },
                                MatchArm { pattern: Pattern::Bool(false), body: tail_body },
                            ],
                        };
                        if arm_prefix.is_empty() { case_expr } else { scoped(arm_prefix, case_expr) }
                    }
                    DirectArm::Variant { mut prefix, scrutinee, pattern, then_body } => {
                        if !arm_prefix.is_empty() {
                            let mut combined = arm_prefix;
                            combined.append(&mut prefix);
                            prefix = combined;
                        }
                        let case_expr = Expr::Case {
                            scrutinee: Box::new(scrutinee),
                            arms: vec![
                                MatchArm { pattern, body: then_body },
                                MatchArm { pattern: Pattern::Wildcard, body: tail_body },
                            ],
                        };
                        if prefix.is_empty() { case_expr } else { scoped(prefix, case_expr) }
                    }
                };
                tail_body = vec![Statement::Expr(expr)];
            }
            if let Some(Statement::Expr(root_expr)) = tail_body.pop() {
                let mut prefix_stmts = vec![body.remove(0)];
                prefix_stmts.extend(map_prefix);
                return Ok(scoped(prefix_stmts, root_expr));
            }
        }
        Ok(scoped(body, Expr::Case { scrutinee: Box::new(choice), arms: selected }))
    }

    fn lower_list_prefixes(
        &self, scrutinee: Expr, arms: Vec<CaseArm>, id: &str,
    ) -> Result<Expr, Diagnostic> {
        // Lengths at or above the cutoff satisfy the same length tests.
        // Select an arm before binding its variables or running its body.
        let mut cutoff = 0;
        let mut has_tests = false;
        for arm in &arms {
            has_tests |= arm.guard.is_some();
            match &arm.pattern {
                CasePattern::List(list) => {
                    cutoff = cutoff.max(list.cutoff());
                    has_tests |= list.constrained() || !arm.pattern.repeated().is_empty();
                }
                CasePattern::Ordinary(Pattern::Wildcard) => {}
                _ => return self.fail("bracket cases use sequence patterns and a wildcard"),
            }
        }
        let mut selections = vec![None; cutoff + 1];
        let mut constrained_cases = HashSet::new();
        for (index, CaseArm { pattern, guard, .. }) in arms.iter().enumerate() {
            let list = match pattern { CasePattern::List(list) => Some(list), _ => None };
            let repetitions = pattern.repetition_key();
            let constrained = guard.is_some() || list.is_some_and(ListPattern::constrained) || !repetitions.is_empty();
            if let Some(list) = list.filter(|_| constrained) {
                let key = (list.test_key(), repetitions);
                if constrained_cases.contains(&key) {
                    return self.fail(format!("list pattern branch {} is unreachable", index + 1));
                }
                if guard.is_none() { constrained_cases.insert(key); }
            }
            let mut reachable = false;
            for (length, selected) in selections.iter_mut().enumerate() {
                if selected.is_none() && list.is_none_or(|list| list.matches_length(length)) {
                    reachable = true;
                    // A constrained element can fail even at a matching length.
                    if !constrained {
                        *selected = Some(index as u64);
                    }
                }
            }
            if !reachable {
                return self.fail(format!("list pattern branch {} is unreachable", index + 1));
            }
        }
        let exhaustive = selections.iter().all(Option::is_some);
        let unmatched = arms.len() as u64;
        let scanned = format!("{PREFIX}_{id}_sequence");
        let scrutinee = arms.iter().fold(scrutinee, |subject, arm| match &arm.pattern {
            CasePattern::List(list) => list.subject(subject),
            _ => subject,
        });
        let mut body = vec![
            binding(scanned.clone(), call(SCAN, vec![scrutinee, Expr::UnsignedInteger(cutoff as u64)])),
        ];
        let mut coverage = LengthCoverage::default();
        if selections[cutoff].is_some() {
            coverage.tail_from = Some(cutoff);
        }
        for (length, selected) in selections.iter().enumerate().take(cutoff) {
            if selected.is_some() {
                coverage.exact.insert(length);
            }
        }
        let unique_len_dispatch = !has_tests && exhaustive && {
            let mut used = vec![false; arms.len()];
            selections.iter().all(|s| s.is_some_and(|idx| {
                let i = idx as usize;
                if i < used.len() && !used[i] { used[i] = true; true } else { false }
            }))
        };
        let bucket_len_dispatch = !unique_len_dispatch
            && exhaustive
            && cutoff <= 4
            && arms.len() <= 16
            && arms.iter().all(|a| a.pattern.repeated().is_empty());
        if unique_len_dispatch {
            let mut arm_bodies: Vec<Option<Vec<Statement>>> = arms.into_iter().map(|CaseArm { pattern, body, .. }| {
                let mut bindings = Vec::new();
                if let CasePattern::List(list) = pattern {
                    let mut capture = Capture::bindings();
                    capture.list(&list, &scanned);
                    bindings = capture.body;
                }
                bindings.extend(body);
                Some(bindings)
            }).collect();
            let direct_arms = selections.into_iter().enumerate().map(|(length, selected)| {
                let idx = selected.unwrap() as usize;
                MatchArm {
                    pattern: if length == cutoff { Pattern::Wildcard } else { Pattern::UnsignedInteger(length as u64) },
                    body: arm_bodies[idx].take().unwrap(),
                }
            }).collect();
            let len_scrutinee = call(SEQUENCE_LEN, vec![Expr::Variable(scanned.clone()), Expr::UnsignedInteger(cutoff as u64)]);
            body.push(Statement::Expr(Expr::Case { scrutinee: Box::new(len_scrutinee), arms: direct_arms }));
        } else if bucket_len_dispatch {
            let mut direct_arms = Vec::with_capacity(cutoff + 1);
            for length in 0..=cutoff {
                let mut bucket: Vec<&CaseArm> = Vec::new();
                for arm in &arms {
                    let matches_len = match &arm.pattern {
                        CasePattern::List(list) => list.matches_length(length),
                        CasePattern::Ordinary(Pattern::Wildcard) => true,
                        _ => false,
                    };
                    if !matches_len { continue; }
                    bucket.push(arm);
                    let unconditional = arm.guard.is_none()
                        && match &arm.pattern {
                            CasePattern::List(list) => !list.constrained(),
                            CasePattern::Ordinary(Pattern::Wildcard) => true,
                            _ => false,
                        };
                    if unconditional { break; }
                }
                let build_arm_body = |arm: &CaseArm| -> Vec<Statement> {
                    let mut stmts = Vec::new();
                    if let CasePattern::List(list) = &arm.pattern {
                        let mut capture = Capture::bindings();
                        capture.list(list, &scanned);
                        stmts = capture.body;
                    }
                    stmts.extend(arm.body.iter().cloned());
                    stmts
                };
                let last = bucket.pop().expect("exhaustive bucket has unconditional tail");
                let mut tail_body = build_arm_body(last);
                for arm in bucket.into_iter().rev() {
                    let mut elem_cond = Expr::Boolean(true);
                    let mut cap_body = Vec::new();
                    if let CasePattern::List(list) = &arm.pattern {
                        let mut sizes = PatternSizes::collect("test", |visit| list.visit_names(visit));
                        for (pos, el) in list.heads.iter().enumerate() {
                            if let Some(t) = test_member(el, call(SEQUENCE_ITEM, vec![Expr::Variable(scanned.clone()), Expr::UnsignedInteger(pos as u64)]), &mut sizes) {
                                elem_cond = if elem_cond == Expr::Boolean(true) { t } else { binary("&&", elem_cond, t) };
                            }
                        }
                        elem_cond = sizes.predicate(elem_cond);
                        let mut capture = Capture::bindings();
                        capture.list(list, &scanned);
                        cap_body = capture.body;
                    }
                    let cond = with_guard(elem_cond, arm.guard.as_ref(), || cap_body.clone());
                    let mut then_body = cap_body;
                    then_body.extend(arm.body.iter().cloned());
                    let expr = Expr::Case {
                        scrutinee: Box::new(cond),
                        arms: vec![
                            MatchArm { pattern: Pattern::Bool(true), body: then_body },
                            MatchArm { pattern: Pattern::Bool(false), body: tail_body },
                        ],
                    };
                    tail_body = vec![Statement::Expr(expr)];
                }
                direct_arms.push(MatchArm {
                    pattern: if length == cutoff { Pattern::Wildcard } else { Pattern::UnsignedInteger(length as u64) },
                    body: tail_body,
                });
            }
            let len_scrutinee = call(SEQUENCE_LEN, vec![Expr::Variable(scanned.clone()), Expr::UnsignedInteger(cutoff as u64)]);
            body.push(Statement::Expr(Expr::Case { scrutinee: Box::new(len_scrutinee), arms: direct_arms }));
        } else {
            let choice = if has_tests {
                select_constrained_arm(&mut body, &arms, &scanned, id, cutoff)
            } else {
                let choices = selections.into_iter().enumerate().map(|(length, selected)| MatchArm {
                    pattern: if length == cutoff { Pattern::Wildcard } else { Pattern::UnsignedInteger(length as u64) },
                    body: vec![Statement::Expr(Expr::UnsignedInteger(selected.unwrap_or(unmatched)))],
                }).collect();
                Expr::Case {
                    scrutinee: Box::new(call(SEQUENCE_LEN, vec![Expr::Variable(scanned.clone()), Expr::UnsignedInteger(cutoff as u64)])),
                    arms: choices,
                }
            };
            let choice = if exhaustive { choice } else {
                coverage.coverage_call(choice, Expr::Variable(scanned.clone()))
            };
            let last_arm = arms.len() - 1;
            let selected_arms = arms.into_iter().enumerate().map(|(index, CaseArm { pattern, body, .. })| {
                let mut bindings = Vec::new();
                if let CasePattern::List(list) = pattern {
                    let mut capture = Capture::bindings();
                    capture.list(&list, &scanned);
                    bindings = capture.body;
                }
                bindings.extend(body);
                MatchArm {
                    pattern: if exhaustive && index == last_arm { Pattern::Wildcard } else { Pattern::UnsignedInteger(index as u64) },
                    body: bindings,
                }
            }).collect();
            body.push(Statement::Expr(Expr::Case { scrutinee: Box::new(choice), arms: selected_arms }));
        }
        Ok(Expr::Case {
            scrutinee: Box::new(Expr::Boolean(true)),
            arms: vec![MatchArm { pattern: Pattern::Wildcard, body }],
        })
    }
}

fn select_constrained_arm(
    body: &mut Vec<Statement>, arms: &[CaseArm], scanned: &str, id: &str, cutoff: usize,
) -> Expr {
    let unmatched = arms.len() as u64;
    let choice_name = format!("{PREFIX}_{id}_choice");
    let length_name = format!("{PREFIX}_{id}_length");
    let choice = Expr::Variable(choice_name.clone());
    let length = Expr::Variable(length_name.clone());
    body.push(binding(choice_name, Expr::UnsignedInteger(unmatched)));
    body.push(binding(length_name, call(SEQUENCE_LEN, vec![Expr::Variable(scanned.into()), Expr::UnsignedInteger(cutoff as u64)])));
    for (index, CaseArm { pattern, guard, .. }) in arms.iter().enumerate() {
        let mut condition = binary("==", choice.clone(), Expr::UnsignedInteger(unmatched));
        if let CasePattern::List(list) = pattern {
            condition = binary("&&", condition, test_list(list, scanned, length.clone()));
            condition = with_repeated(condition, pattern.repeated(), |capture| capture.list(list, scanned));
            condition = with_guard(condition, guard.as_ref(), || {
                let mut captures = Capture::bindings();
                captures.list(list, scanned);
                captures.body
            });
        } else {
            condition = with_guard(condition, guard.as_ref(), Vec::new);
        }
        select_arm(body, &choice, condition, index);
    }
    choice
}

fn select_arm(body: &mut Vec<Statement>, choice: &Expr, condition: Expr, index: usize) {
    body.push(Statement::If {
        condition,
        then_body: vec![Statement::Expr(binary("=", choice.clone(), Expr::UnsignedInteger(index as u64)))],
        else_body: Vec::new(),
    });
}

enum PatternName<'a> {
    Bind(&'a str),
    Size { name: &'a str, pattern_id: &'a str },
}

// A size expression sees only earlier bindings in this pattern or outer locals.
#[derive(Default)]
struct PatternSizes {
    slots: HashMap<String, String>,
    bound: HashSet<String>,
}

impl PatternSizes {
    fn collect<'a>(phase: &str, walk: impl FnOnce(&mut dyn FnMut(PatternName<'a>))) -> Self {
        let mut seen = HashSet::new();
        let mut sizes = Self::default();
        walk(&mut |event| match event {
            PatternName::Bind(name) => { if name != "_" { seen.insert(name); } }
            PatternName::Size { name, pattern_id } if seen.contains(name) => {
                sizes.slots.entry(name.into()).or_insert_with(|| format!("{PREFIX}_{pattern_id}_{phase}_size_{name}"));
            }
            PatternName::Size { .. } => {}
        });
        sizes
    }

    fn bind(&mut self, name: &str) -> Option<String> {
        let slot = self.slots.get(name)?;
        self.bound.insert(name.into()).then(|| slot.clone())
    }

    fn resolve(&self, name: &str) -> Expr {
        Expr::Variable(if self.bound.contains(name) { self.slots[name].clone() } else { name.into() })
    }

    fn store(&mut self, name: &str, value: impl FnOnce() -> Expr) -> Option<Statement> {
        self.bind(name).map(|slot| Statement::Expr(binary("=", Expr::Variable(slot), value())))
    }

    fn predicate(&self, result: Expr) -> Expr {
        if self.slots.is_empty() { return result; }
        let mut names: Vec<_> = self.slots.values().collect();
        names.sort();
        scoped(names.into_iter().map(|name| u64_binding(name.clone(), Expr::UnsignedInteger(0))).collect(), result)
    }
}

fn u64_binding(name: String, value: Expr) -> Statement {
    Statement::Let { name, ty: Some(Type { name: "u64".into(), arguments: vec![] }), value }
}

fn test_list(list: &ListPattern, heads: &str, length: Expr) -> Expr {
    let mut sizes = PatternSizes::collect("test", |visit| list.visit_names(visit));
    let result = test_list_members(list, heads, length, &mut sizes);
    sizes.predicate(result)
}

fn test_list_members(list: &ListPattern, heads: &str, length: Expr, sizes: &mut PatternSizes) -> Expr {
    // Short circuit each length check before indexing its prefix.
    let mut condition = binary(
        if list.tail.is_some() { ">=" } else { "==" },
        length, Expr::UnsignedInteger(list.heads.len() as u64),
    );
    for (position, element) in list.heads.iter().enumerate() {
        if let Some(test) = test_member(element, head_at(heads, position), sizes) {
            condition = binary("&&", condition, test);
        }
    }
    condition
}

fn is_pure_map_key(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Atom(_)
            | Expr::Integer(_)
            | Expr::UnsignedInteger(_)
            | Expr::WideInteger(_)
            | Expr::String(_)
            | Expr::Char(_)
            | Expr::Boolean(_)
            | Expr::Variable(_)
    )
}

fn hoist_dynamic_map_keys(element: &mut ListElement, prefix: &mut Vec<Statement>) {
    match element {
        ListElement::Map(map) => {
            for (idx, (key, pat)) in map.entries.iter_mut().enumerate() {
                if !is_pure_map_key(key) {
                    let kvar = format!("{PREFIX}_{}_dyn_key_{idx}", map.id);
                    let expr = std::mem::replace(key, call("clone", vec![Expr::Variable(kvar.clone())]));
                    prefix.push(binding(kvar, expr));
                }
                hoist_dynamic_map_keys(pat, prefix);
            }
        }
        ListElement::Nested(list) => {
            for head in &mut list.heads {
                hoist_dynamic_map_keys(head, prefix);
            }
        }
        ListElement::Record(record) => {
            for (_, pat) in &mut record.fields {
                hoist_dynamic_map_keys(pat, prefix);
            }
        }
        ListElement::Variant(variant) => {
            if let Some(payload) = variant.payload.as_deref_mut() {
                hoist_dynamic_map_keys(payload, prefix);
            }
        }
        ListElement::Binding(_)
        | ListElement::Pinned(_)
        | ListElement::Literal(_)
        | ListElement::IntegerRange { .. }
        | ListElement::String(_)
        | ListElement::Char(_)
        | ListElement::Binary(_) => {}
    }
}

fn is_allowed_map_pattern_key(expr: &Expr) -> bool {
    match expr {
        Expr::Integer(_)
        | Expr::UnsignedInteger(_)
        | Expr::WideInteger(_)
        | Expr::Float(_)
        | Expr::Boolean(_)
        | Expr::String(_)
        | Expr::Atom(_)
        | Expr::Char(_)
        | Expr::Variable(_) => true,
        Expr::Group(inner) => is_allowed_map_pattern_key(inner),
        Expr::Call { callee, arguments } if arguments.is_empty() => {
            matches!(callee.as_ref(), Expr::Variable(sym) if crate::constant_name(sym).is_some())
        }
        Expr::Unary { operator, operand } if operator == "-" || operator == "+" => matches!(
            operand.as_ref(),
            Expr::Integer(_) | Expr::UnsignedInteger(_) | Expr::WideInteger(_) | Expr::Float(_)
        ),
        _ => false,
    }
}

fn map_value(key: &Expr, map: &str) -> Expr {
    call("map_get", vec![Expr::Variable(map.into()), key.clone()])
}

fn variant_check(subject: Expr, pattern: Pattern, success: Expr, failure: Expr) -> Expr {
    let subject = if matches!(pattern, Pattern::Variant { .. }) { call(VARIANT_PROBE, vec![subject]) } else { subject };
    Expr::Case { scrutinee: Box::new(subject), arms: vec![
        MatchArm { pattern, body: vec![Statement::Expr(success)] },
        MatchArm { pattern: Pattern::Wildcard, body: vec![Statement::Expr(failure)] },
    ] }
}

fn collect_expr_vars(expr: &Expr, out: &mut HashSet<String>) {
    let mut cloned = expr.clone();
    fn walk(e: &mut Expr, out: &mut HashSet<String>) {
        if let Expr::Variable(name) = e {
            out.insert(name.clone());
            return;
        }
        crate::ast_walk::children(e, &mut |child| walk(child, out));
    }
    walk(&mut cloned, out);
}

fn is_pure_guard_binding(expr: &Expr) -> bool {
    match expr {
        Expr::Integer(_) | Expr::UnsignedInteger(_) | Expr::WideInteger(_)
        | Expr::Float(_) | Expr::Boolean(_) | Expr::String(_) | Expr::Atom(_)
        | Expr::Char(_) | Expr::Variable(_) => true,
        Expr::Group(inner) | Expr::Typed { expression: inner, .. }
        | Expr::Unary { operand: inner, .. } | Expr::Field { base: inner, .. } => {
            is_pure_guard_binding(inner)
        }
        Expr::Binary { left, right, .. } => {
            is_pure_guard_binding(left) && is_pure_guard_binding(right)
        }
        Expr::Index { base, index } => {
            is_pure_guard_binding(base) && is_pure_guard_binding(index)
        }
        Expr::Slice { base, start, end } => {
            is_pure_guard_binding(base)
                && start.as_ref().is_none_or(|e| is_pure_guard_binding(e))
                && end.as_ref().is_none_or(|e| is_pure_guard_binding(e))
        }
        Expr::Call { callee, arguments } => {
            matches!(callee.as_ref(), Expr::Variable(name) if matches!(
                name.as_str(),
                CASE_BIND | MATCH_BIND | MATCH_INDEXED_ITEM | MATCH_INDEXED_TAIL | MATCH_UNWRAP | SEQUENCE_ITEM
                | "binary_slice" | "len" | "clone" | "str_slice" | "map_get" | "map_at"
            )) && arguments.iter().all(is_pure_guard_binding)
        }
        _ => false,
    }
}

fn prune_guard_bindings(bindings: Vec<Statement>, guard: &Expr) -> Vec<Statement> {
    if bindings.is_empty() {
        return bindings;
    }
    let mut needed = HashSet::new();
    collect_expr_vars(guard, &mut needed);
    let mut kept = Vec::with_capacity(bindings.len());
    for stmt in bindings.into_iter().rev() {
        let keep = match &stmt {
            Statement::Let { name, value, .. } => {
                needed.contains(name) || !is_pure_guard_binding(value)
            }
            _ => true,
        };
        if keep {
            if let Statement::Let { value, .. } = &stmt {
                collect_expr_vars(value, &mut needed);
            } else {
                let mut cloned = vec![stmt.clone()];
                crate::ast_walk::block(&mut cloned, &mut |e| collect_expr_vars(e, &mut needed));
            }
            kept.push(stmt);
        }
    }
    kept.reverse();
    kept
}

fn with_guard(condition: Expr, guard: Option<&Expr>, bindings: impl FnOnce() -> Vec<Statement>) -> Expr {
    let Some(guard) = guard else { return condition; };
    let bindings = prune_guard_bindings(bindings(), guard);
    let guard = if bindings.is_empty() { guard.clone() } else { scoped(bindings, guard.clone()) };
    binary("&&", condition, guard)
}

fn test_element(element: &ListElement, subject: Expr) -> Option<Expr> {
    let mut sizes = PatternSizes::collect("test", |visit| element.visit_names(visit));
    test_member(element, subject, &mut sizes).map(|result| sizes.predicate(result))
}

fn test_member(element: &ListElement, subject: Expr, sizes: &mut PatternSizes) -> Option<Expr> {
    Some(match element {
            ListElement::Binding(name) => return sizes.store(name, || subject).map(|store| scoped(vec![store], Expr::Boolean(true))),
            ListElement::Pinned(name) => call(MATCH_EQUAL, vec![subject, Expr::Variable(name.clone())]),
            ListElement::String(text) => call("str_eq", vec![subject, Expr::String(text.clone())]),
            ListElement::Char(character) => binary("==", subject, Expr::Char(*character)),
            ListElement::Binary(bytes) => bytes.test(subject, sizes),
            ListElement::IntegerRange{start,end,inclusive,id}=>{
                fn bound(n:i128)->Expr{
                    i64::try_from(n).map(Expr::Integer).unwrap_or_else(|_|Expr::UnsignedInteger(n as u64))
                }
                let name=format!("{PREFIX}_{id}_range_subject");
                let value=Expr::Variable(name.clone());
                scoped(vec![binding(name,subject)],binary("&&",
                    binary(">=",value.clone(),bound(*start)),
                    binary(if *inclusive{"<="}else{"<"},value,bound(*end))))
            }
            ListElement::Literal(literal) => Expr::Case {
                scrutinee: Box::new(subject),
                arms: vec![
                    MatchArm { pattern: literal.clone(), body: vec![Statement::Expr(Expr::Boolean(true))] },
                    MatchArm { pattern: Pattern::Wildcard, body: vec![Statement::Expr(Expr::Boolean(false))] },
                ],
            },
            ListElement::Nested(nested) => {
                let scanned = format!("{PREFIX}_{}_test_sequence", nested.id);
                let length = call(SEQUENCE_LEN, vec![Expr::Variable(scanned.clone()), Expr::UnsignedInteger(nested.cutoff() as u64)]);
                let body = vec![
                    binding(scanned.clone(), call(SCAN, vec![subject, Expr::UnsignedInteger(nested.cutoff() as u64)])),
                ];
                scoped(body, test_list_members(nested, &scanned, length, sizes))
            }
            ListElement::Record(record) => {
                let name = format!("{PREFIX}_{}_test_record", record.id);
                let shape = Expr::Record { name: record.name.clone(), fields: record.fields.iter()
                    .map(|(field, _)| (field.clone(), Expr::Boolean(true))).collect() };
                let body = vec![binding(name.clone(), call(MATCH_SHAPE, vec![subject, shape]))];
                let mut result: Option<Expr> = None;
                for (member, test) in &record.fields {
                    if let Some(test) = test_member(test, call("clone", vec![field(&name, member.clone())]), sizes) {
                        result = Some(match result {
                            Some(prev) => binary("&&", prev, test),
                            None => test,
                        });
                    }
                }
                let result = result.unwrap_or(Expr::Boolean(true));
                scoped(body, result)
            }
            ListElement::Map(map) => {
                let name = format!("{PREFIX}_{}_test_map", map.id);
                let body = vec![binding(name.clone(), call(MATCH_SHAPE, vec![subject, Expr::String("Map".into())]))];
                let mut result = Expr::Boolean(true);
                for (index, (key, pattern)) in map.entries.iter().enumerate() {
                    let payload = format!("{PREFIX}_{}_map_value_{index}", map.id);
                    let test = if let Some(test) = test_member(pattern, Expr::Variable(payload.clone()), sizes) {
                        Expr::Case { scrutinee: Box::new(map_value(key, &name)), arms: vec![
                            MatchArm { pattern: Pattern::Variant { name: "Some".into(), binding: Some(payload) },
                                body: vec![Statement::Expr(test)] },
                            MatchArm { pattern: Pattern::Variant { name: "None".into(), binding: None },
                                body: vec![Statement::Expr(Expr::Boolean(false))] },
                        ] }
                    } else {
                        call("map_has", vec![Expr::Variable(name.clone()), key.clone()])
                    };
                    result = binary("&&", result, test);
                }
                scoped(body, result)
            }
            ListElement::Variant(variant) => {
                let name = format!("{PREFIX}_{}_test_payload", variant.id);
                let test = variant.payload.as_deref().and_then(|payload|
                    test_member(payload, Expr::Variable(name.clone()), sizes));
                let binding = if test.is_some() { name } else { "_".into() };
                variant_check(subject, variant.branch(binding), test.unwrap_or(Expr::Boolean(true)), Expr::Boolean(false))
            }
        })
}

fn with_repeated<'a>(condition: Expr, repeated: HashSet<&'a str>, collect: impl FnOnce(&mut Capture<'a>)) -> Expr {
    if repeated.is_empty() { return condition; }
    let mut capture = Capture { repeated: Some(repeated), ..Capture::bindings() };
    collect(&mut capture);
    let test = capture.tests.into_iter().reduce(|left, right| binary("&&", left, right))
        .expect("repeated bindings have equality tests");
    binary("&&", condition, scoped(capture.body, test))
}

struct Capture<'a> {
    sizes: PatternSizes,
    body: Vec<Statement>,
    tests: Vec<Expr>,
    seen: HashMap<&'a str, String>,
    repeated: Option<HashSet<&'a str>>,
    assign: bool,
}

impl<'a> Capture<'a> {
    fn bindings() -> Self {
        Self { sizes: PatternSizes::default(), body: Vec::new(), tests: Vec::new(), seen: HashMap::new(), repeated: None, assign: false }
    }

    fn needed(&self, name: &str) -> bool {
        name != "_" && self.repeated.as_ref().is_none_or(|names| names.contains(name))
    }

    fn capture(&mut self, name: &'a str, value: Expr) {
        let value = if let Some(slot) = self.sizes.bind(name) {
            self.body.push(u64_binding(slot.clone(), value));
            Expr::Variable(slot)
        } else { value };
        if !self.needed(name) { return; }
        if let Some(first) = self.seen.get(name) {
            if self.repeated.is_some() {
                let cmp_local = format!("{PREFIX}_repeat_cmp_{}_{}", self.seen.len(), self.tests.len());
                self.body.push(binding(cmp_local.clone(), value));
                self.tests.push(call(
                    MATCH_EQUAL,
                    vec![Expr::Variable(first.clone()), Expr::Variable(cmp_local)],
                ));
            }
            return;
        }
        let local = if self.repeated.is_some() { format!("{PREFIX}_repeat_{}",self.seen.len()) } else { name.into() };
        let value = if self.assign { call(MATCH_BIND, vec![value]) }
            else if self.repeated.is_none() { call(CASE_BIND, vec![value]) } else { value };
        self.body.push(binding(local.clone(), value));
        self.seen.insert(name, local);
    }

    fn tuple_fields(&mut self, tuple: &'a RecordPattern, subject: &str) {
        for (index, (member, pattern)) in tuple.fields.iter().enumerate() {
            let value = field(subject, member.clone());
            let temporary = || format!("{TUPLE_BINDING_PREFIX}member_{}_{index}", tuple.id);
            match pattern {
                ListElement::Binding(name) if name == "_" => self.body.push(binding(temporary(), value)),
                ListElement::Binding(name) => self.capture(name, value),
                ListElement::Record(nested) => {
                    let name = temporary();
                    self.body.push(binding(name.clone(), value));
                    self.tuple_fields(nested, &name);
                }
                _ => unreachable!("plain tuples have only nested tuple and binding patterns"),
            }
        }
    }

    fn list(&mut self, list: &'a ListPattern, scanned: &str) {
        self.sizes = PatternSizes::collect(self.phase(), |visit| list.visit_names(visit));
        self.list_members(list, scanned);
    }

    fn list_members(&mut self, list: &'a ListPattern, scanned: &str) {
        for (index, element) in list.heads.iter().enumerate() { self.member(element, head_at(scanned, index)); }
        if let Some(tail) = &list.tail {
            self.capture(tail, call(SEQUENCE_TAIL, vec![Expr::Variable(scanned.into()), Expr::UnsignedInteger(list.heads.len() as u64)]));
        }
    }

    fn phase(&self) -> &'static str {
        if self.repeated.is_some() { "repeat" } else { "bind" }
    }

    fn element(&mut self, element: &'a ListElement, subject: Expr) {
        self.sizes = PatternSizes::collect(self.phase(), |visit| element.visit_names(visit));
        self.member(element, subject);
    }

    fn member(&mut self, element: &'a ListElement, subject: Expr) {
        if !element.binds() { return; }
        let phase = self.phase();
        match element {
            ListElement::Binding(name) => self.capture(name, subject),
            ListElement::Nested(nested) => {
                let scanned = format!("{PREFIX}_{}_{phase}_sequence", nested.id);
                self.body.push(binding(scanned.clone(), call(SCAN, vec![
                    subject, Expr::UnsignedInteger(nested.heads.len() as u64),
                ])));
                self.list_members(nested, &scanned);
            }
            ListElement::Record(record) => {
                let name = format!("{PREFIX}_{}_{phase}_record", record.id);
                self.body.push(binding(name.clone(), subject));
                for (member, pattern) in &record.fields {
                    self.member(pattern, call("clone", vec![field(&name, member.clone())]));
                }
            }
            ListElement::Map(map) => {
                let any_needed = self.repeated.is_some()
                    || map.entries.iter().any(|(_, pattern)| pattern.binds());
                if any_needed {
                    let name = format!("{PREFIX}_{}_{phase}_map", map.id);
                    self.body.push(binding(name.clone(), subject));
                    for (key, pattern) in &map.entries {
                        if self.repeated.is_some() || pattern.binds() {
                            self.member(pattern, call(MATCH_UNWRAP, vec![map_value(key, &name)]));
                        }
                    }
                }
            }
            ListElement::Variant(variant) => {
                if let Some(payload) = &variant.payload {
                    let (_, name) = variant.name.rsplit_once("::").unwrap_or(("", &variant.name));
                    self.member(payload, call(MATCH_UNWRAP, vec![subject, Expr::String(name.into())]));
                }
            }
            ListElement::Binary(bytes) => bytes.capture(self, subject, phase),
            ListElement::Pinned(_) | ListElement::Literal(_) | ListElement::IntegerRange{..} | ListElement::String(_) | ListElement::Char(_) => {}
        }
    }
}

fn simple_arm(pattern: CasePattern, mut body: Vec<Statement>) -> MatchArm {
    let (pattern, mut bindings) = match pattern {
        CasePattern::Ordinary(pattern) => (pattern, Vec::new()),
        CasePattern::Aggregate(ListElement::Variant(variant)) =>
            (variant.shallow().expect("shallow case variant"), Vec::new()),
        CasePattern::Aggregate(_) => unreachable!("aggregate has its own lowering"),
        CasePattern::List(_) => unreachable!("bracket patterns use sequence lowering"),
    };
    bindings.append(&mut body);
    MatchArm { pattern, body: bindings }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_failure_requires_an_exit_and_does_not_bind_on_failure(){
        for source in [
            "f(v: Option<i64>): i64 -> Some(n) = v else return 0 end, n.",
            "f(v: Option<i64>): i64 -> n = 8, Some(n) = v else return n end, n.",
            "f(v: Option<i64>): i64 -> sum = 0, for i in 0..4 { Some(n) = v else continue end, sum += n }, sum.",
        ]{assert!(parse(source).is_ok(),"{source}");}
        for source in [
            "f(v: Option<i64>): i64 -> Some(n) = v else 0 end, n.",
            "f(v: i64): i64 -> n = v else return 0 end, n.",
            "f(v: Option<i64>, flag: bool): i64 -> Some(n) = v else if flag -> return 0 end end, n.",
        ]{assert!(parse(source).is_err(),"{source}");}
    }

    #[test]
    fn integer_ranges_work_in_case_heads_and_nested_patterns(){
        for source in [
            "f(x: i64): i64 -> case x of -2..=2 -> 1; 3..10 -> 2; _ -> 0 end.",
            "f(0..=5: i64): i64 -> 1; f(_: i64): i64 -> 0.",
            "f(x: Option<i64>): i64 -> case x of Some(1..=9) -> 1; _ -> 0 end.",
            "f(x: u64): i64 -> case x of 18446744073709551614..=18446744073709551615 -> 1; _ -> 0 end.",
        ]{assert!(parse(source).is_ok(),"{source}");}
        for pattern in ["9..=1","1..1","true..=false","1..='x'"]{
            let source=format!("f(x: i64): i64 -> case x of {pattern} -> 1; _ -> 0 end.");
            assert!(parse(&source).is_err(),"{source}");
        }
    }

    #[test]
    fn parses_when_guards_after_patterns() {
        assert!(parse("f(xs: [i64; 1]): i64 ->
            case xs of [head | rest] when head > 0 andalso len(rest) == 0 -> head; _ -> 0 end
        .").is_ok());
        assert!(parse("fn f(x: i64) -> i64 { case x of _ when -> 0; _ -> 1 end }").is_err());
        assert!(parse("fn f(when: i64) -> i64 { 1 }").is_err());
    }

    #[test]
    fn rejects_invalid_list_patterns_and_reserved_bindings() {
        for pattern in ["[head,]", "[head | tail | more]", "[head | 1]", "[head | [tail]",
            "{a, b", "Point {x: a, x: b}", "#{'key' := a, 'key' := b}", "#{1 := a, (1) := b}",
            "#{'key' => a}"] {
            let source = format!("main(): i64 -> case items of {pattern} -> 1; _ -> 0 end.");
            assert!(parse(&source).is_err(), "accepted {pattern}");
        }
        assert!(parse("fn main()->i64 { __cel_list_pattern_tail = 1; 0 }").is_err());
        assert!(parse("const x: i64 = 1; fn main()->i64 { case point of Point {x} -> x end }").is_err());
    }

    #[test]
    fn accepts_repeated_bindings_and_composite_patterns() {
        for pattern in ["[a, a]", "[[a], [a]]", "[a | [a]]", "Point {x: a, y: a}",
            "{Point {x: a}, #{'key' := a}}", "#{true := {a, a}}"] {
            let source = format!("main(): i64 -> case items of {pattern} -> 1; _ -> 0 end.");
            assert!(parse(&source).is_ok(), "rejected {pattern}");
        }
    }

    #[test]
    fn parses_binary_segments_and_rejects_invalid_tail_positions() {
        for source in [
            r#"main() -> <<1, "λ", byte, rest/binary>> = value ."#,
            r#"main() -> <<len:16/big, body:len/binary, rest/bytes>> = value ."#,
            r#"main() -> <<x:32/little-signed, f:64/float-big, cp/utf8>> = value ."#,
            r#"main() -> {"ready", c'λ', <<>>} = value ."#,
            "main() -> case value of <<>> -> 0; <<_, _/binary>> -> 1 end .",
        ] {
            assert!(parse(source).is_ok(), "{source}");
        }
        for pattern in ["<<-1>>", "<<256>>", "<<true>>", "<<0/binary>>",
            "<<tail/binary, x>>", "<<_, tail/binary, _/binary>>", "<<c'x'>>"] {
            let source = format!("main() -> {pattern} = value.");
            assert!(parse(&source).is_err(), "accepted {source}");
        }
    }

    #[test]
    fn scheme_a_bitfields_utf16_utf32_and_alignment_diagnostics() {
        for ok_src in [
            "main(): Binary -> return <<1:1, 0:3, 2:4, 1:1, 125:7>> .",
            "main(a: i64, b: u64): Binary -> return <<a:4/signed, b:12/big, 0x123456:24/little, -42:48/signed>> .",
            r#"main(cp: u64): Binary -> return <<"hi🚀"/utf16-little, cp/utf16-big, "中"/utf32-big, cp/utf32-little>> ."#,
            "main(raw: Binary): Binary -> return <<lo:4, hi:4 || <<hi:4, lo:4>> <= raw>> .",
            "main(raw: Binary): u64 -> case raw of <<f:4, n:12, body:n/binary, -3:4/signed, tag:4>> -> f + len(body) + tag; _ -> 0 end .",
        ] {
            assert!(parse(ok_src).is_ok(), "unexpectedly rejected: {ok_src}");
        }

        for bad_src in [
            "fn main() -> Binary { return <<1:3>>; }",
            "fn main(b: Binary) -> Binary { return <<1:4, b/binary>>; }",
            "fn main() -> Binary { return <<1:5, 1.5:32/float>>; }",
            r#"fn main() -> Binary { return <<1:4, "a"/utf8>>; }"#,
            "fn main(cp: u64) -> Binary { return <<1:2, cp/utf16>>; }",
            "fn main() -> Binary { return <<1:65>>; }",
            "fn main() -> Binary { return <<1:9/unit:8>>; }",
            "fn main() -> Binary { return <<1:0>>; }",
            r#"fn main() -> Binary { return <<"hi":4/utf16>>; }"#,
            r#"fn main() -> Binary { return <<"hi"/utf16-unit:8>>; }"#,
            "fn main(cp: u64) -> Binary { return <<cp/utf16-signed>>; }",
            r#"fn main() -> Binary { return <<"hi":4/utf32>>; }"#,
            r#"fn main() -> Binary { return <<"hi"/utf32-unit:8>>; }"#,
            "fn main(cp: u64) -> Binary { return <<cp/utf32-signed>>; }",
            r#"fn main() -> Binary { return <<"hi"/binary>>; }"#,
            "fn main(x: Binary) -> u64 { case x of <<a:3>> -> a; _ -> 0 end }",
            "fn main(x: Binary) -> u64 { case x of <<a:4, rest/binary>> -> a; _ -> 0 end }",
            "fn main(x: Binary) -> u64 { case x of <<0xD800/utf16>> -> 1; _ -> 0 end }",
            "fn main(x: Binary) -> u64 { case x of <<0x110000/utf32>> -> 1; _ -> 0 end }",
            "fn main(x: Binary) -> u64 { case x of <<-1/utf16>> -> 1; _ -> 0 end }",
            "fn main(raw: Binary) -> Binary { return <<1:3 || <<b>> <= raw>>; }",
            "fn main(raw: Binary) -> Binary { return <<b || <<>> <= raw>>; }",
            "fn main(raw: Binary) -> Binary { return <<b || <<b:8, rest/binary>> <= raw>>; }",
        ] {
            assert!(parse(bad_src).is_err(), "unexpectedly accepted invalid Scheme A syntax: {bad_src}");
        }
    }

    #[test]
    fn list_patterns_support_more_than_60_prefix_elements() {
        let prefix = vec!["_"; 75].join(", ");
        let source = |suffix: &str| format!("main(): i64 -> case items of [{prefix} | {suffix}] -> 1; _ -> 0 end.");
        assert!(parse(&source("[_]")).is_ok());
        assert!(parse(&source("[_, _]")).is_ok());
    }
}
