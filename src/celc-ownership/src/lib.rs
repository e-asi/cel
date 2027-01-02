//! Static ownership, non-escaping read-only parameter fixed-point inference,
//! and root-frozen read-only pattern-matching analysis for source AST.
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use celc_hir::aggregates::AggregateTypes;
use celc_parser::{
    Actor, ComprehensionOutput, Expr, Function, Item, MatchArm, Parameter, Program, Qualifier,
    Statement, Type,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Copy,
    Owned,
    Borrow,
    Vector(Box<Kind>),
    Map(Box<Kind>, Box<Kind>),
    Bytes,
    Nominal(String),
    Tuple(Vec<Kind>),
    Option(Box<Kind>),
    Result(Box<Kind>, Box<Kind>),
}

impl Kind {
    fn is_owned(&self) -> bool {
        !matches!(self, Self::Copy | Self::Borrow)
    }

    fn payload(&self, name: &str, types: &AggregateTypes) -> Self {
        match (self, name) {
            (Self::Copy, _) => Self::Copy,
            (Self::Option(value), "Some")
            | (Self::Result(value, _), "Ok")
            | (Self::Result(_, value), "Err") => value.as_ref().clone(),
            (Self::Nominal(nominal), qualified) => types
                .variant_payload(nominal, qualified)
                .flatten()
                .map(|ty| Scanner::ty(ty, types))
                .unwrap_or(Self::Owned),
            _ => Self::Owned,
        }
    }

    fn tuple(elements: Vec<Self>) -> Self {
        if elements.iter().all(|element| *element == Self::Copy) {
            Self::Copy
        } else {
            Self::Tuple(elements)
        }
    }

    /// Sound upper-bound join (`⊔`) across heterogeneous or sibling-scope bindings sharing
    /// a variable name. `Self::Owned` is the conservative top element (`⊤`) where `is_owned()`
    /// is `true` and every projection (`field`, `index`, `slice`, `payload`) yields `Self::Owned`.
    fn join_sound(&self, other: &Self) -> Self {
        if self == other {
            return self.clone();
        }
        match (self, other) {
            (Self::Vector(a), Self::Vector(b)) => Self::Vector(Box::new(a.join_sound(b))),
            (Self::Map(k1, v1), Self::Map(k2, v2)) => {
                Self::Map(Box::new(k1.join_sound(k2)), Box::new(v1.join_sound(v2)))
            }
            (Self::Option(a), Self::Option(b)) => Self::Option(Box::new(a.join_sound(b))),
            (Self::Result(o1, e1), Self::Result(o2, e2)) => {
                Self::Result(Box::new(o1.join_sound(o2)), Box::new(e1.join_sound(e2)))
            }
            (Self::Tuple(xs), Self::Tuple(ys)) if xs.len() == ys.len() => Self::tuple(
                xs.iter()
                    .zip(ys)
                    .map(|(x, y)| x.join_sound(y))
                    .collect(),
            ),
            _ => Self::Owned,
        }
    }
}

fn upsert_local_kind(locals: &mut HashMap<String, Kind>, name: &str, kind: Kind) -> bool {
    if name == "_" {
        return false;
    }
    if let Some(existing) = locals.get_mut(name) {
        let joined = existing.join_sound(&kind);
        if *existing != joined {
            *existing = joined;
            true
        } else {
            false
        }
    } else {
        locals.insert(name.to_owned(), kind);
        true
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Binding {
    kind: Kind,
    moved: bool,
    /// Moved field paths (e.g. "left", "inner.text") for partial moves on structs/tuples.
    moved_fields: HashSet<String>,
    /// Conservative roots of live local borrows. A branch may borrow
    /// different values, so their union is retained until scope exit.
    borrowed_from: Vec<String>,
    /// True when this binding is a non-consuming read-only pattern/destructuring view
    /// into an outer owned value (`borrowed_from` names the frozen root(s)).
    borrowed_view: bool,
    /// Lexical scope depth at which this binding was introduced (for NLL view expiration).
    decl_depth: usize,
}

impl Binding {
    fn owned_or_copy(kind: Kind) -> Self {
        Self {
            kind,
            moved: false,
            moved_fields: HashSet::new(),
            borrowed_from: Vec::new(),
            borrowed_view: false,
            decl_depth: 0,
        }
    }

    fn is_active_borrow(&self) -> bool {
        !self.moved && (self.kind == Kind::Borrow || self.borrowed_view)
    }
}

fn expr_mentions_ident(expr: &Expr, target: &str) -> bool {
    match expr {
        Expr::Variable(name) => name == target,
        Expr::Typed { expression, .. }
        | Expr::Group(expression)
        | Expr::Field { base: expression, .. }
        | Expr::Unary { operand: expression, .. } => expr_mentions_ident(expression, target),
        Expr::Binary { left, right, .. }
        | Expr::Index { base: left, index: right } => {
            expr_mentions_ident(left, target) || expr_mentions_ident(right, target)
        }
        Expr::Slice { base, start, end } => {
            expr_mentions_ident(base, target)
                || start.as_deref().is_some_and(|e| expr_mentions_ident(e, target))
                || end.as_deref().is_some_and(|e| expr_mentions_ident(e, target))
        }
        Expr::Call { callee, arguments } => {
            expr_mentions_ident(callee, target)
                || arguments.iter().any(|a| expr_mentions_ident(a, target))
        }
        Expr::Record { fields, .. } => fields.iter().any(|(_, v)| expr_mentions_ident(v, target)),
        Expr::Array(items) | Expr::BinaryLiteral(items) => {
            items.iter().any(|v| expr_mentions_ident(v, target))
        }
        Expr::MapLiteral(entries) => entries
            .iter()
            .any(|(k, v)| expr_mentions_ident(k, target) || expr_mentions_ident(v, target)),
        Expr::Case { scrutinee, arms } => {
            expr_mentions_ident(scrutinee, target)
                || arms.iter().any(|a| stmts_mention_ident(&a.body, target))
        }
        Expr::Try(t) => {
            stmts_mention_ident(&t.body, target)
                || t.of_matcher
                    .as_ref()
                    .is_some_and(|(s, e)| s != target && expr_mentions_ident(e, target))
                || t.catch_matcher
                    .as_ref()
                    .is_some_and(|(s, _, e)| s != target && expr_mentions_ident(e, target))
                || stmts_mention_ident(&t.after_body, target)
        }
        Expr::Comprehension { output, qualifiers } => {
            comprehension_any(output, qualifiers, |e| expr_mentions_ident(e, target))
        }
        Expr::Integer(_)
        | Expr::UnsignedInteger(_)
        | Expr::WideInteger(_)
        | Expr::Char(_)
        | Expr::Float(_)
        | Expr::Boolean(_)
        | Expr::String(_)
        | Expr::Atom(_) => false,
    }
}

fn stmt_mentions_ident(stmt: &Statement, target: &str) -> bool {
    match stmt {
        Statement::Let { value, .. } | Statement::Expr(value) => expr_mentions_ident(value, target),
        Statement::Return(value) => value.as_ref().is_some_and(|e| expr_mentions_ident(e, target)),
        Statement::Block(body) => stmts_mention_ident(body, target),
        Statement::If {
            condition,
            then_body,
            else_body,
        } => {
            expr_mentions_ident(condition, target)
                || stmts_mention_ident(then_body, target)
                || stmts_mention_ident(else_body, target)
        }
        Statement::While { condition, body } => {
            expr_mentions_ident(condition, target) || stmts_mention_ident(body, target)
        }
        Statement::For { iterable, body, .. } => {
            expr_mentions_ident(iterable, target) || stmts_mention_ident(body, target)
        }
        Statement::Match { scrutinee, arms } => {
            expr_mentions_ident(scrutinee, target)
                || arms.iter().any(|a| stmts_mention_ident(&a.body, target))
        }
        Statement::Break | Statement::Continue => false,
    }
}

fn stmts_mention_ident(stmts: &[Statement], target: &str) -> bool {
    stmts.iter().any(|s| stmt_mentions_ident(s, target))
}


fn field_path(expr: &Expr) -> Option<(&str, String)> {
    match expr {
        Expr::Group(inner) | Expr::Typed { expression: inner, .. } => field_path(inner),
        Expr::Field { base, name } => {
            let mut inner = base.as_ref();
            while let Expr::Group(next) | Expr::Typed { expression: next, .. } = inner {
                inner = next;
            }
            match inner {
                Expr::Variable(root) => Some((root.as_str(), name.clone())),
                Expr::Field { .. } => {
                    let (root, prefix) = field_path(inner)?;
                    Some((root, format!("{prefix}.{name}")))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn field_paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || (b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'.')
        || (a.len() > b.len() && a.starts_with(b) && a.as_bytes()[b.len()] == b'.')
}

fn conflicts_field(moved: &HashSet<String>, path: &str) -> bool {
    moved.iter().any(|existing| field_paths_overlap(existing, path))
}

#[derive(Clone)]
struct LoopExits {
    visible: HashSet<String>,
    breaks: Vec<HashMap<String, Binding>>,
    continues: Vec<HashMap<String, Binding>>,
}

#[derive(Clone)]
struct Scanner {
    bindings: HashMap<String, Binding>,
    errors: Vec<Diagnostic>,
    loops: Vec<LoopExits>,
    /// Functions are already specialized by the CLI; only declarations
    /// from this program may supply a Copy result classification.
    returns: Arc<HashMap<String, Kind>>,
    readonly_params: Arc<HashMap<String, Vec<bool>>>,
    suspending_fns: Arc<HashSet<String>>,
    types: Arc<AggregateTypes>,
    reserved_mutations: HashSet<String>,
    /// Active read-only owned argument borrows `(root_var, Option<field_path>)` held for the duration
    /// of an enclosing `Expr::Call` so a later argument in the same call cannot move or mutate the
    /// same place without cloning.
    active_call_borrows: Vec<(String, Option<String>)>,
    /// Current lexical scope depth (incremented on blocks, match arms, comprehensions).
    scope_depth: usize,
    /// Pending future continuations `(cont_depth, mentioned_borrowed_views)` for NLL view expiration.
    view_continuations: Vec<(usize, Vec<String>)>,
    /// Stack of active `try` protected regions `(entry_depth, moved_vars, moved_fields)` capturing any
    /// outer Owned variable moved at any point before a potential fault or early exit.
    try_move_trackers: Vec<TryMoveTracker>,
    /// Shared recursive/fixed-point budget. A per-loop cap alone would
    /// permit exponential scans of maliciously nested while loops.
    fuel: usize,
}

type TryMoveTracker = (usize, HashSet<String>, HashMap<String, HashSet<String>>);

fn comprehension_any(
    output: &ComprehensionOutput,
    qualifiers: &[Qualifier],
    mut test: impl FnMut(&Expr) -> bool,
) -> bool {
    let head = match output {
        ComprehensionOutput::List(value) => test(value),
        ComprehensionOutput::Map { key, value } => test(key) || test(value),
        ComprehensionOutput::Binary(values) => values.iter().any(&mut test),
    };
    head || qualifiers.iter().any(|qualifier| match qualifier {
        Qualifier::Generate { iterable, .. }
        | Qualifier::MapGenerate { iterable, .. }
        | Qualifier::BinaryGenerate { iterable, .. } => test(iterable),
        Qualifier::Filter(condition) => test(condition),
    })
}

impl Scanner {
    fn new() -> Self {
        Self {
            bindings: HashMap::new(),
            errors: Vec::new(),
            loops: Vec::new(),
            returns: Arc::new(HashMap::new()),
            readonly_params: Arc::new(HashMap::new()),
            suspending_fns: Arc::new(HashSet::new()),
            types: Arc::new(AggregateTypes::default()),
            reserved_mutations: HashSet::new(),
            active_call_borrows: Vec::new(),
            scope_depth: 0,
            view_continuations: Vec::new(),
            try_move_trackers: Vec::new(),
            fuel: 100_000,
        }
    }

    fn push_view_continuation(
        &mut self,
        depth: usize,
        mentions: impl Fn(&str) -> bool,
    ) -> bool {
        let mut hit = Vec::new();
        for (name, b) in &self.bindings {
            if b.borrowed_view && !b.moved && depth >= b.decl_depth && mentions(name) {
                hit.push(name.clone());
            }
        }
        if hit.is_empty() {
            false
        } else {
            self.view_continuations.push((depth, hit));
            true
        }
    }

    fn pop_view_continuation(&mut self, pushed: bool) {
        if pushed {
            self.view_continuations.pop();
        }
    }

    fn record_try_move(&mut self, name: &str, decl_depth: usize, field: Option<&str>) {
        for (entry_depth, moved_vars, moved_fields) in &mut self.try_move_trackers {
            if decl_depth <= *entry_depth {
                match field {
                    None => {
                        moved_vars.insert(name.to_owned());
                    }
                    Some(f) => {
                        moved_fields
                            .entry(name.to_owned())
                            .or_default()
                            .insert(f.to_owned());
                    }
                }
            }
        }
    }

    fn is_view_live_now(&self, view_name: &str, decl_depth: usize) -> bool {
        self.view_continuations
            .iter()
            .any(|(depth, names)| *depth >= decl_depth && names.iter().any(|n| n == view_name))
    }

    fn with_returns(
        returns: &Arc<HashMap<String, Kind>>,
        readonly_params: &Arc<HashMap<String, Vec<bool>>>,
        suspending_fns: &Arc<HashSet<String>>,
        types: &Arc<AggregateTypes>,
    ) -> Self {
        let mut scanner = Self::new();
        scanner.returns = Arc::clone(returns);
        scanner.readonly_params = Arc::clone(readonly_params);
        scanner.suspending_fns = Arc::clone(suspending_fns);
        scanner.types = Arc::clone(types);
        scanner
    }

    fn diagnose(&mut self, code: &'static str, message: impl Into<String>) {
        let message = message.into();
        if !self
            .errors
            .iter()
            .any(|error| error.code == code && error.message == message)
        {
            self.errors.push(Diagnostic { code, message });
        }
    }

    fn ty(ty: &Type, types: &AggregateTypes) -> Kind {
        match ty.name.as_str() {
            "bool" | "atom" | "char" | "i128" | "u128" | "i8" | "i16" | "i32" | "i64"
            | "u8" | "u16" | "u32" | "u64" | "f32" | "f64"
                if ty.arguments.is_empty() =>
            {
                Kind::Copy
            }
            "Option" if ty.arguments.len() == 1 => {
                let inner = Self::ty(&ty.arguments[0], types);
                if inner == Kind::Copy {
                    Kind::Copy
                } else {
                    Kind::Option(Box::new(inner))
                }
            }
            "Result" if ty.arguments.len() == 2 => {
                let ok = Self::ty(&ty.arguments[0], types);
                let error = Self::ty(&ty.arguments[1], types);
                if ok == Kind::Copy && error == Kind::Copy {
                    Kind::Copy
                } else {
                    Kind::Result(Box::new(ok), Box::new(error))
                }
            }
            "Vec"
                if ty.arguments.len() == 1
                    && types
                        .value_layout(&ty.arguments[0])
                        .is_some_and(|layout| layout.size > 0) =>
            {
                Kind::Vector(Box::new(Self::ty(&ty.arguments[0], types)))
            }
            "Map" if ty.arguments.len() == 2 && types.value_layout(ty).is_some() => Kind::Map(
                Box::new(Self::ty(&ty.arguments[0], types)),
                Box::new(Self::ty(&ty.arguments[1], types)),
            ),
            "Binary" if ty.arguments.is_empty() => Kind::Bytes,
            celc_parser::TUPLE_TYPE => {
                Kind::tuple(ty.arguments.iter().map(|arg| Self::ty(arg, types)).collect())
            }
            "Array" if types.is_copy_type(ty) => Kind::Copy,
            "Slice"
                if ty.arguments.len() == 1
                    && types
                        .value_layout(&ty.arguments[0])
                        .is_some_and(|layout| layout.size > 0) =>
            {
                let inner = Self::ty(&ty.arguments[0], types);
                if inner == Kind::Copy {
                    Kind::Copy
                } else {
                    Kind::Vector(Box::new(inner))
                }
            }
            name if ty.arguments.is_empty() && types.is_copy_nominal(name) => Kind::Copy,
            name if ty.arguments.is_empty() && types.is_valid_nominal(name) => {
                Kind::Nominal(name.to_owned())
            }
            name if name.starts_with('&') => Kind::Borrow,
            _ => Kind::Owned,
        }
    }

    fn parameters(&mut self, params: &[Parameter]) {
        for parameter in params {
            self.bindings.insert(
                parameter.name.clone(),
                Binding::owned_or_copy(Self::ty(&parameter.ty, &self.types)),
            );
        }
    }

    fn root_closure_for(&self, root_name: &str) -> Vec<String> {
        let mut roots = vec![root_name.to_owned()];
        let mut idx = 0usize;
        while idx < roots.len() {
            let cur = roots[idx].clone();
            if let Some(rb) = self.bindings.get(&cur) {
                for r in &rb.borrowed_from {
                    if !roots.contains(r) {
                        roots.push(r.clone());
                    }
                }
            }
            idx += 1;
        }
        roots
    }

    fn borrow_roots(&self, expr: &Expr) -> Vec<String> {
        match expr {
            Expr::Unary { operator, operand } if operator == "&" => {
                fn root(expr: &Expr) -> Option<&str> {
                    match expr {
                        Expr::Variable(name) => Some(name),
                        Expr::Group(inner) | Expr::Field { base: inner, .. } | Expr::Index { base: inner, .. } => {
                            root(inner)
                        }
                        _ => None,
                    }
                }
                if let Some(name) = root(operand) {
                    if let Some(binding) = self.bindings.get(name) {
                        if binding.is_active_borrow() && !binding.borrowed_from.is_empty() {
                            return binding.borrowed_from.clone();
                        }
                    }
                    return vec![name.to_owned()];
                }
                self.borrow_roots(operand)
            }
            Expr::Variable(name) => self
                .bindings
                .get(name)
                .map(|binding| binding.borrowed_from.clone())
                .unwrap_or_default(),
            Expr::Group(inner) | Expr::Typed { expression: inner, .. } => self.borrow_roots(inner),
            Expr::Try(t) => {
                let mut roots = Vec::new();
                if let Some((_, of_e)) = &t.of_matcher {
                    for r in self.borrow_roots(of_e) {
                        if !roots.contains(&r) {
                            roots.push(r);
                        }
                    }
                } else if let Some(Statement::Expr(tail)) = t.body.last() {
                    for r in self.borrow_roots(tail) {
                        if !roots.contains(&r) {
                            roots.push(r);
                        }
                    }
                }
                if let Some((_, _, catch_e)) = &t.catch_matcher {
                    for r in self.borrow_roots(catch_e) {
                        if !roots.contains(&r) {
                            roots.push(r);
                        }
                    }
                }
                roots
            }
            Expr::Case { arms, .. } => {
                let mut roots = Vec::new();
                for arm in arms {
                    if let Some(Statement::Expr(value)) = arm.body.last() {
                        let mut local_aliases: HashMap<&str, Vec<String>> = HashMap::new();
                        for stmt in &arm.body[..arm.body.len() - 1] {
                            if let Statement::Let { name, value: init, .. } = stmt {
                                let mut init_roots = self.borrow_roots(init);
                                if init_roots.is_empty() {
                                    if let Expr::Variable(src) = init {
                                        if let Some(aliased) = local_aliases.get(src.as_str()) {
                                            init_roots = aliased.clone();
                                        }
                                    }
                                }
                                if !init_roots.is_empty() {
                                    local_aliases.insert(name.as_str(), init_roots);
                                }
                            }
                        }
                        let arm_roots = match value {
                            Expr::Variable(name) if local_aliases.contains_key(name.as_str()) => {
                                local_aliases[name.as_str()].clone()
                            }
                            _ => self.borrow_roots(value),
                        };
                        for root in arm_roots {
                            if !roots.contains(&root) {
                                roots.push(root);
                            }
                        }
                    }
                }
                roots
            }
            _ => Vec::new(),
        }
    }

    fn warn_escaping_roots(&mut self, state: &HashMap<String, Binding>, visible: &HashSet<String>) {
        for (name, binding) in state {
            if !visible.contains(name)
                || !(Self::has_borrow(&binding.kind) || binding.borrowed_view)
                || binding.moved
            {
                continue;
            }
            for root in &binding.borrowed_from {
                if !visible.contains(root) {
                    self.diagnose(
                        "EscapingLocalBorrow",
                        format!("reference {name} borrows local {root} beyond its lexical scope"),
                    );
                }
            }
        }
    }

    fn borrowed_root(expr: &Expr) -> Option<&str> {
        match expr {
            Expr::Variable(name) => Some(name.as_str()),
            Expr::Group(inner) | Expr::Field { base: inner, .. } | Expr::Index { base: inner, .. } => {
                Self::borrowed_root(inner)
            }
            Expr::Call { callee, arguments } => {
                if let Expr::Variable(name) = callee.as_ref() {
                    if is_pattern_projection_intrinsic(name) {
                        return arguments.first().and_then(Self::borrowed_root);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn assigned_local(expr: &Expr) -> Option<&str> {
        match expr {
            Expr::Variable(name) => Some(name),
            Expr::Group(inner) => Self::assigned_local(inner),
            _ => None,
        }
    }

    fn nominal_kind(&self, name: &str) -> Kind {
        if self.types.is_copy_nominal(name) {
            Kind::Copy
        } else if self.types.is_valid_nominal(name) {
            Kind::Nominal(name.to_owned())
        } else {
            Kind::Owned
        }
    }

    fn field_kind(&self, base: &Kind, name: &str) -> Kind {
        match base {
            Kind::Copy => Kind::Copy,
            Kind::Nominal(nominal) => self
                .types
                .field_type(nominal, name)
                .map(|ty| Self::ty(ty, &self.types))
                .unwrap_or(Kind::Owned),
            Kind::Tuple(elements) => elements
                .iter()
                .enumerate()
                .find_map(|(index, kind)| {
                    (name == celc_parser::tuple_field(elements.len(), index)).then(|| kind.clone())
                })
                .unwrap_or(Kind::Owned),
            _ => Kind::Owned,
        }
    }

    fn inferred_kind(&self, expr: &Expr, locals: &HashMap<String, Kind>) -> Kind {
        infer_expr_kind(expr, locals, &self.returns, &self.types)
    }

    fn qualifier_bindings(&self, qualifier: &Qualifier, source: Kind) -> Vec<(String, Kind)> {
        match qualifier {
            Qualifier::Generate { name, .. } => vec![(
                name.clone(),
                match source {
                    Kind::Copy => Kind::Copy,
                    Kind::Vector(element) => *element,
                    _ => Kind::Owned,
                },
            )],
            Qualifier::MapGenerate { key, value, .. } => {
                let (key_kind, value_kind) = match source {
                    Kind::Map(key, value) => (*key, *value),
                    _ => (Kind::Owned, Kind::Owned),
                };
                vec![(key.clone(), key_kind), (value.clone(), value_kind)]
            }
            Qualifier::BinaryGenerate { name, .. } => vec![(name.clone(), Kind::Copy)],
            Qualifier::Filter(_) => Vec::new(),
        }
    }

    fn comprehension_kind(
        &self,
        output: &ComprehensionOutput,
        qualifiers: &[Qualifier],
        locals: &HashMap<String, Kind>,
    ) -> Kind {
        infer_comprehension_kind(output, qualifiers, locals, &self.returns, &self.types)
    }

    fn scan_comprehension(
        &mut self,
        output: &ComprehensionOutput,
        qualifiers: &[Qualifier],
        index: usize,
    ) {
        if self.fuel == 0 {
            self.diagnose(
                "OwnershipAnalysisLimit",
                "comprehension ownership traversal exceeded its safety budget",
            );
            return;
        }
        self.fuel -= 1;
        let Some(qualifier) = qualifiers.get(index) else {
            match output {
                ComprehensionOutput::List(value) => {
                    self.expr(value, true);
                }
                ComprehensionOutput::Map { key, value } => {
                    self.expr(key, false);
                    self.expr(value, true);
                }
                ComprehensionOutput::Binary(values) => {
                    for value in values {
                        self.expr(value, true);
                    }
                }
            }
            return;
        };
        if let Qualifier::Filter(condition) = qualifier {
            self.expr(condition, false);
            fn boolean(expr: &Expr) -> Option<bool> {
                match expr {
                    Expr::Boolean(value) => Some(*value),
                    Expr::Group(inner) => boolean(inner),
                    _ => None,
                }
            }
            match boolean(condition) {
                Some(false) => {}
                Some(true) => self.scan_comprehension(output, qualifiers, index + 1),
                None => {
                    let skipped = self.bindings.clone();
                    self.scan_comprehension(output, qualifiers, index + 1);
                    self.merge(skipped);
                }
            }
            return;
        }
        let iterable = match qualifier {
            Qualifier::Generate { iterable, .. }
            | Qualifier::MapGenerate { iterable, .. }
            | Qualifier::BinaryGenerate { iterable, .. } => iterable,
            Qualifier::Filter(_) => unreachable!(),
        };
        let source = self.expr(iterable, false);
        let initial = self.bindings.clone();
        let visible = initial.keys().cloned().collect::<HashSet<_>>();
        let mut fresh = Vec::new();
        let mut names = visible.clone();
        for (name, kind) in self.qualifier_bindings(qualifier, source) {
            if name == "_" {
                continue;
            }
            if !names.insert(name.clone()) {
                self.diagnose(
                    "DuplicateBinding",
                    format!("comprehension binding shadows existing local {name}"),
                );
            } else {
                fresh.push((name, kind));
            }
        }
        let mut header = initial.clone();
        let mut exit = initial.clone();
        let max_passes = initial
            .len()
            .saturating_mul(initial.len().saturating_add(3))
            .saturating_add(4)
            .min(256);
        let mut converged = false;
        for _ in 0..max_passes {
            self.bindings = header.clone();
            Self::union(&mut exit, &header);
            for (name, kind) in &fresh {
                self.bindings
                    .insert(name.clone(), Binding::owned_or_copy(kind.clone()));
            }
            self.scan_comprehension(output, qualifiers, index + 1);
            let after = self.bindings.clone();
            self.warn_escaping_roots(&after, &visible);
            let mut next = initial.clone();
            Self::union(&mut next, &after);
            if next == header {
                converged = true;
                break;
            }
            header = next;
        }
        if !converged {
            self.diagnose(
                "OwnershipLoopAnalysisLimit",
                "comprehension move/borrow analysis did not converge within its safety budget",
            );
        }
        self.bindings = exit;
    }

    fn finish_projection(&mut self, place: &Expr, kind: &Kind, consume: bool) {
        if let Some(root) = Self::borrowed_root(place) {
            self.expr(&Expr::Variable(root.to_owned()), consume && kind.is_owned());
        }
    }

    fn live_borrow_of(&self, name: &str) -> bool {
        self.bindings.iter().any(|(owner, binding)| {
            owner != name
                && binding.is_active_borrow()
                && binding.borrowed_from.iter().any(|root| root == name)
                && (!binding.borrowed_view || self.is_view_live_now(owner, binding.decl_depth))
        })
    }

    fn is_borrowed_view_binding(&self, name: &str) -> bool {
        self.bindings.get(name).is_some_and(|b| b.borrowed_view)
    }

    fn has_call_borrow_conflict(&self, root: &str, path: Option<&str>) -> bool {
        self.active_call_borrows.iter().any(|(b_root, b_path)| {
            if b_root != root {
                return false;
            }
            match (b_path.as_deref(), path) {
                (None, _) | (_, None) => true,
                (Some(bp), Some(p)) => field_paths_overlap(bp, p),
            }
        })
    }

    fn place_field_prefix(expr: &Expr) -> Option<String> {
        if let Some((_, path)) = field_path(expr) {
            return Some(path);
        }
        match expr {
            Expr::Group(inner)
            | Expr::Typed { expression: inner, .. }
            | Expr::Index { base: inner, .. }
            | Expr::Slice { base: inner, .. } => Self::place_field_prefix(inner),
            _ => None,
        }
    }

    fn collect_uncloned_place_borrows(&self, expr: &Expr, out: &mut Vec<(String, Option<String>)>) {
        match expr {
            Expr::Variable(name) => {
                if let Some(binding) = self.bindings.get(name) {
                    out.push((name.clone(), None));
                    if binding.borrowed_view {
                        for r in &binding.borrowed_from {
                            out.push((r.clone(), None));
                        }
                    }
                }
            }
            Expr::Field { base, .. } => {
                if let Some((root, path)) = field_path(expr) {
                    if let Some(binding) = self.bindings.get(root) {
                        out.push((root.to_owned(), Some(path)));
                        if binding.borrowed_view {
                            for r in &binding.borrowed_from {
                                out.push((r.clone(), None));
                            }
                        }
                        return;
                    }
                }
                self.collect_uncloned_place_borrows(base, out);
            }
            Expr::Index { base, .. }
            | Expr::Slice { base, .. }
            | Expr::Group(base)
            | Expr::Typed { expression: base, .. } => {
                self.collect_uncloned_place_borrows(base, out);
            }
            Expr::Case { arms, .. } => {
                for arm in arms {
                    if let Some(Statement::Expr(tail)) = arm.body.last() {
                        self.collect_uncloned_place_borrows(tail, out);
                    }
                }
            }
            Expr::Try(t) => {
                if let Some((_, of_e)) = &t.of_matcher {
                    self.collect_uncloned_place_borrows(of_e, out);
                } else if let Some(Statement::Expr(tail)) = t.body.last() {
                    self.collect_uncloned_place_borrows(tail, out);
                }
                if let Some((_, _, catch_e)) = &t.catch_matcher {
                    self.collect_uncloned_place_borrows(catch_e, out);
                }
            }
            Expr::Call { callee, arguments } => {
                if let Expr::Variable(name) = callee.as_ref() {
                    if is_pattern_projection_intrinsic(name) {
                        if let Some(first) = arguments.first() {
                            self.collect_uncloned_place_borrows(first, out);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn has_borrow(kind: &Kind) -> bool {
        match kind {
            Kind::Borrow => true,
            Kind::Tuple(items) => items.iter().any(Self::has_borrow),
            Kind::Option(inner) => Self::has_borrow(inner),
            Kind::Result(ok, err) => Self::has_borrow(ok) || Self::has_borrow(err),
            _ => false,
        }
    }

    fn contains_borrow(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Case { scrutinee, arms } => {
                self.contains_borrow(scrutinee)
                    || arms.iter().any(|arm| {
                        celc_parser::block_has_expression(&arm.body, &|expr| {
                            self.contains_borrow(expr)
                        })
                    })
            }
            Expr::Try(t) => {
                celc_parser::block_has_expression(&t.body, &|e| self.contains_borrow(e))
                    || t.of_matcher.as_ref().is_some_and(|(_, e)| self.contains_borrow(e))
                    || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| self.contains_borrow(e))
                    || celc_parser::block_has_expression(&t.after_body, &|e| self.contains_borrow(e))
            }
            Expr::Typed { expression, .. } => self.contains_borrow(expression),
            Expr::Variable(name) => self
                .bindings
                .get(name)
                .is_some_and(|b| !b.moved && Self::has_borrow(&b.kind)),
            Expr::Unary { operator, operand } => {
                operator == "&" || self.contains_borrow(operand)
            }
            Expr::Group(inner) | Expr::Field { base: inner, .. } => self.contains_borrow(inner),
            Expr::Binary { left, right, .. } => {
                self.contains_borrow(left) || self.contains_borrow(right)
            }
            Expr::Call { callee, arguments } => {
                self.contains_borrow(callee)
                    || arguments.iter().any(|arg| self.contains_borrow(arg))
            }
            Expr::Record { fields, .. } => {
                fields.iter().any(|(_, value)| self.contains_borrow(value))
            }
            Expr::Array(values) => values.iter().any(|value| self.contains_borrow(value)),
            Expr::MapLiteral(entries) => entries
                .iter()
                .any(|(key, value)| self.contains_borrow(key) || self.contains_borrow(value)),
            Expr::BinaryLiteral(values) => values.iter().any(|value| self.contains_borrow(value)),
            Expr::Comprehension { output, qualifiers } => {
                comprehension_any(output, qualifiers, |value| self.contains_borrow(value))
            }
            Expr::Index { base, index } => {
                self.contains_borrow(base) || self.contains_borrow(index)
            }
            Expr::Slice { base, start, end } => {
                self.contains_borrow(base)
                    || start.as_deref().is_some_and(|value| self.contains_borrow(value))
                    || end.as_deref().is_some_and(|value| self.contains_borrow(value))
            }
            Expr::Integer(_)
            | Expr::UnsignedInteger(_)
            | Expr::WideInteger(_)
            | Expr::Char(_)
            | Expr::Float(_)
            | Expr::Boolean(_)
            | Expr::String(_)
            | Expr::Atom(_) => false,
        }
    }

    fn contains_actor_state(expr: &Expr) -> bool {
        match expr {
            Expr::Case { scrutinee, arms } => {
                Self::contains_actor_state(scrutinee)
                    || arms.iter().any(|arm| {
                        celc_parser::block_has_expression(&arm.body, &Self::contains_actor_state)
                    })
            }
            Expr::Try(t) => {
                celc_parser::block_has_expression(&t.body, &Self::contains_actor_state)
                    || t.of_matcher.as_ref().is_some_and(|(_, e)| Self::contains_actor_state(e))
                    || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| Self::contains_actor_state(e))
                    || celc_parser::block_has_expression(&t.after_body, &Self::contains_actor_state)
            }
            Expr::Typed { expression, .. } => Self::contains_actor_state(expression),
            Expr::Variable(name) => name == "state",
            Expr::Unary { operand, .. }
            | Expr::Group(operand)
            | Expr::Field { base: operand, .. } => Self::contains_actor_state(operand),
            Expr::Binary { left, right, .. } => {
                Self::contains_actor_state(left) || Self::contains_actor_state(right)
            }
            Expr::Call { callee, arguments } => {
                Self::contains_actor_state(callee)
                    || arguments.iter().any(Self::contains_actor_state)
            }
            Expr::Record { fields, .. } => {
                fields.iter().any(|(_, value)| Self::contains_actor_state(value))
            }
            Expr::Array(values) => values.iter().any(Self::contains_actor_state),
            Expr::MapLiteral(entries) => entries.iter().any(|(key, value)| {
                Self::contains_actor_state(key) || Self::contains_actor_state(value)
            }),
            Expr::BinaryLiteral(values) => values.iter().any(Self::contains_actor_state),
            Expr::Comprehension { output, qualifiers } => {
                comprehension_any(output, qualifiers, Self::contains_actor_state)
            }
            Expr::Index { base, index } => {
                Self::contains_actor_state(base) || Self::contains_actor_state(index)
            }
            Expr::Slice { base, start, end } => {
                Self::contains_actor_state(base)
                    || start.as_deref().is_some_and(Self::contains_actor_state)
                    || end.as_deref().is_some_and(Self::contains_actor_state)
            }
            Expr::Integer(_)
            | Expr::UnsignedInteger(_)
            | Expr::WideInteger(_)
            | Expr::Char(_)
            | Expr::Float(_)
            | Expr::Boolean(_)
            | Expr::String(_)
            | Expr::Atom(_) => false,
        }
    }

    fn begin_vector_mutation_place(&mut self, place: Option<&Expr>, name: &str) -> bool {
        let fpath = place.and_then(Self::place_field_prefix);
        if self.is_borrowed_view_binding(name)
            || self.live_borrow_of(name)
            || self.has_call_borrow_conflict(name, fpath.as_deref())
        {
            self.diagnose(
                "AssignWhileBorrowed",
                format!("cannot mutate {name} while a local reference borrows it"),
            );
        }
        let fresh = self.reserved_mutations.insert(name.to_owned());
        if !fresh {
            self.diagnose(
                "ConflictingVectorMutation",
                format!("nested mutation of {name} must be split into separate statements"),
            );
        }
        fresh
    }

    fn vector_mutation(&mut self, name: &str, arguments: &[Expr]) -> Kind {
        let receiver = match arguments.first().and_then(Self::borrowed_root) {
            Some(rname) if self.bindings.contains_key(rname) => Some(rname.to_owned()),
            _ => {
                if name.starts_with("str_") {
                    self.diagnose(
                        "StringMutationReceiver",
                        "String mutation requires a stable local Variable/Field/Index place",
                    );
                } else if name.starts_with("map_") || name.starts_with("binary_") {
                    self.diagnose(
                        "CollectionMutationReceiver",
                        "Map/Binary mutation requires a stable local Variable/Field/Index place",
                    );
                } else {
                    self.diagnose(
                        "VectorMutationReceiver",
                        "Vec mutation requires a stable local Variable/Field/Index place",
                    );
                }
                None
            }
        };
        let tail_args = if arguments.len() > 1 { &arguments[1..] } else { &[] };
        let pushed_recv = self.push_view_continuation(self.scope_depth, |v| {
            tail_args.iter().any(|a| expr_mentions_ident(a, v))
        });
        let reserved = receiver
            .as_ref()
            .is_some_and(|rname| self.begin_vector_mutation_place(arguments.first(), rname));
        let receiver_kind = arguments.first().map(|first| self.expr(first, false));
        self.pop_view_continuation(pushed_recv);
        let map_value = match &receiver_kind {
            Some(Kind::Map(_, value)) => (**value).clone(),
            _ => Kind::Owned,
        };
        let element = match receiver_kind {
            Some(Kind::Vector(element)) => *element,
            _ => Kind::Owned,
        };
        for (index, argument) in arguments.iter().enumerate().skip(1) {
            let readonly = matches!(
                name,
                "vec_extend" | "map_put" | "map_remove" | "binary_extend" | "str_push"
            ) && index == 1
                || name == "str_insert" && index == 2
                || name == "str_replace_range" && index == 3;
            let rest = &arguments[index + 1..];
            let p = self.push_view_continuation(self.scope_depth, |v| {
                rest.iter().any(|a| expr_mentions_ident(a, v))
            });
            self.expr(argument, !readonly);
            self.pop_view_continuation(p);
        }
        if let Some(rname) = receiver {
            self.expr(&Expr::Variable(rname.clone()), false);
            if self.is_borrowed_view_binding(&rname) || self.live_borrow_of(&rname) {
                self.diagnose(
                    "AssignWhileBorrowed",
                    format!("cannot mutate {rname} while a local reference borrows it"),
                );
            }
            if reserved {
                self.reserved_mutations.remove(&rname);
            }
        }
        match name {
            "map_remove" => {
                if map_value == Kind::Copy {
                    Kind::Copy
                } else {
                    Kind::Option(Box::new(map_value))
                }
            }
            "vec_pop" => {
                if element == Kind::Copy {
                    Kind::Copy
                } else {
                    Kind::Option(Box::new(element))
                }
            }
            "vec_remove" => element,
            "str_remove_range" => Kind::Owned,
            _ => Kind::Copy,
        }
    }

    fn expr(&mut self, expression: &Expr, consume: bool) -> Kind {
        match expression {
            Expr::Case { scrutinee, arms } => self.scan_match(scrutinee, arms, Some(consume)).1,
            Expr::Try(t) => self.scan_try(t, Some(consume)).1,
            Expr::Typed { expression, .. } => self.expr(expression, consume),
            Expr::Integer(_) | Expr::UnsignedInteger(_) | Expr::Boolean(_) => Kind::Copy,
            Expr::String(_) => Kind::Owned,
            Expr::Atom(_) | Expr::Char(_) | Expr::WideInteger(_) | Expr::Float(_) => Kind::Copy,
            Expr::Array(values) => {
                let mut copy = true;
                let mut elem_kind = Kind::Copy;
                for (i, value) in values.iter().enumerate() {
                    let rest = &values[i + 1..];
                    let p = self.push_view_continuation(self.scope_depth, |v| {
                        rest.iter().any(|e| expr_mentions_ident(e, v))
                    });
                    let k = self.expr(value, true);
                    if i == 0 || elem_kind == Kind::Copy {
                        elem_kind = k.clone();
                    }
                    copy &= k == Kind::Copy;
                    self.pop_view_continuation(p);
                }
                if copy {
                    Kind::Copy
                } else {
                    Kind::Vector(Box::new(elem_kind))
                }
            }
            Expr::MapLiteral(entries) => {
                let mut pair = None;
                for (i, (key, value)) in entries.iter().enumerate() {
                    let rest = &entries[i + 1..];
                    let pk = self.push_view_continuation(self.scope_depth, |v| {
                        expr_mentions_ident(value, v)
                            || rest
                                .iter()
                                .any(|(rk, rv)| expr_mentions_ident(rk, v) || expr_mentions_ident(rv, v))
                    });
                    let key = self.expr(key, false);
                    self.pop_view_continuation(pk);
                    let pv = self.push_view_continuation(self.scope_depth, |v| {
                        rest.iter()
                            .any(|(rk, rv)| expr_mentions_ident(rk, v) || expr_mentions_ident(rv, v))
                    });
                    let value = self.expr(value, true);
                    self.pop_view_continuation(pv);
                    if pair.is_none() {
                        pair = Some((key, value));
                    }
                }
                let (key, value) = pair.unwrap_or((Kind::Owned, Kind::Owned));
                Kind::Map(Box::new(key), Box::new(value))
            }
            Expr::BinaryLiteral(values) => {
                for (i, value) in values.iter().enumerate() {
                    let rest = &values[i + 1..];
                    let p = self.push_view_continuation(self.scope_depth, |v| {
                        rest.iter().any(|e| expr_mentions_ident(e, v))
                    });
                    self.expr(value, true);
                    self.pop_view_continuation(p);
                }
                Kind::Bytes
            }
            Expr::Comprehension { output, qualifiers } => {
                let locals = self
                    .bindings
                    .iter()
                    .map(|(name, binding)| (name.clone(), binding.kind.clone()))
                    .collect();
                let result = self.comprehension_kind(output, qualifiers, &locals);
                self.scan_comprehension(output, qualifiers, 0);
                result
            }
            Expr::Index { base, index } => {
                let p = self.push_view_continuation(self.scope_depth, |v| expr_mentions_ident(index, v));
                let kind = self.expr(base, false);
                self.pop_view_continuation(p);
                self.expr(index, false);
                let element = match kind {
                    Kind::Copy | Kind::Bytes => Kind::Copy,
                    Kind::Vector(element) => *element,
                    _ => Kind::Owned,
                };
                self.finish_projection(expression, &element, consume);
                element
            }
            Expr::Slice { base, start, end } => {
                let pb = self.push_view_continuation(self.scope_depth, |v| {
                    start.as_deref().is_some_and(|s| expr_mentions_ident(s, v))
                        || end.as_deref().is_some_and(|e| expr_mentions_ident(e, v))
                });
                let kind = self.expr(base, false);
                self.pop_view_continuation(pb);
                if let Some(start) = start {
                    let ps = self.push_view_continuation(self.scope_depth, |v| {
                        end.as_deref().is_some_and(|e| expr_mentions_ident(e, v))
                    });
                    self.expr(start, false);
                    self.pop_view_continuation(ps);
                }
                if let Some(end) = end {
                    self.expr(end, false);
                }
                match kind {
                    Kind::Copy => Kind::Copy,
                    Kind::Vector(element) => Kind::Vector(element),
                    Kind::Bytes => Kind::Bytes,
                    _ => Kind::Owned,
                }
            }
            Expr::Record { name, fields } => {
                if name == celc_parser::TUPLE_TYPE {
                    let mut elems = Vec::with_capacity(fields.len());
                    for (i, (_, value)) in fields.iter().enumerate() {
                        let rest = &fields[i + 1..];
                        let p = self.push_view_continuation(self.scope_depth, |v| {
                            rest.iter().any(|(_, rv)| expr_mentions_ident(rv, v))
                        });
                        elems.push(self.expr(value, true));
                        self.pop_view_continuation(p);
                    }
                    return Kind::tuple(elems);
                }
                for (i, (_, value)) in fields.iter().enumerate() {
                    let rest = &fields[i + 1..];
                    let p = self.push_view_continuation(self.scope_depth, |v| {
                        rest.iter().any(|(_, rv)| expr_mentions_ident(rv, v))
                    });
                    self.expr(value, true);
                    self.pop_view_continuation(p);
                }
                self.nominal_kind(name)
            }
            Expr::Variable(name) => {
                if let Some(variant) = self
                    .types
                    .constructor(name)
                    .filter(|variant| variant.payload.is_none())
                {
                    return self.nominal_kind(variant.enum_name);
                }
                if consume
                    && self
                        .bindings
                        .get(name)
                        .is_some_and(|b| b.borrowed_view && b.kind.is_owned() && !b.moved)
                {
                    self.diagnose(
                        "EscapingBorrow",
                        format!("cannot move or escape borrowed pattern binding: {name}"),
                    );
                    return self.bindings[name].kind.clone();
                }
                if consume
                    && self
                        .bindings
                        .get(name)
                        .is_some_and(|binding| binding.kind.is_owned() && !binding.moved)
                    && (self.live_borrow_of(name)
                        || self.reserved_mutations.contains(name)
                        || self.has_call_borrow_conflict(name, None))
                {
                    self.diagnose(
                        "MoveWhileBorrowed",
                        format!("cannot move {name} while a live local reference borrows it"),
                    );
                }
                let Some(binding) = self.bindings.get_mut(name) else {
                    return Kind::Owned;
                };
                if binding.moved {
                    self.diagnose("UseAfterMove", format!("use of moved value: {name}"));
                    return Kind::Owned;
                }
                if !binding.moved_fields.is_empty() {
                    self.diagnose(
                        "UseAfterMove",
                        format!("use of partially moved value: {name}"),
                    );
                    return Kind::Owned;
                }
                let kind = binding.kind.clone();
                let decl_depth = binding.decl_depth;
                let do_move = consume && kind.is_owned() && !binding.borrowed_view;
                if do_move {
                    binding.moved = true;
                    self.record_try_move(name, decl_depth, None);
                }
                kind
            }
            Expr::Field { base, name } => {
                if let Some((root, path)) = field_path(expression) {
                    if !root.starts_with(celc_parser::TUPLE_BINDING_PREFIX)
                        && self.bindings.contains_key(root)
                    {
                        let root_owned = root.to_owned();
                        let parent_kind = self.bindings[&root_owned].kind.clone();
                        let mut kind = parent_kind;
                        for segment in path.split('.') {
                            kind = self.field_kind(&kind, segment);
                        }
                        let root_is_borrowed_view = self.bindings[&root_owned].borrowed_view;
                        let is_borrowed = self.live_borrow_of(&root_owned)
                            || self.reserved_mutations.contains(&root_owned)
                            || self.has_call_borrow_conflict(&root_owned, Some(&path));
                        let (whole_moved, field_moved) = {
                            let binding = &self.bindings[&root_owned];
                            (binding.moved, conflicts_field(&binding.moved_fields, &path))
                        };
                        if whole_moved {
                            self.diagnose(
                                "UseAfterMove",
                                format!("use of moved value: {root_owned}"),
                            );
                            return kind;
                        }
                        if field_moved {
                            self.diagnose(
                                "UseAfterMove",
                                format!("use of moved field: {root_owned}.{path}"),
                            );
                            return kind;
                        }
                        if consume && kind.is_owned() {
                            if root_is_borrowed_view {
                                self.diagnose(
                                    "EscapingBorrow",
                                    format!(
                                        "cannot move field {root_owned}.{path} out of borrowed pattern binding"
                                    ),
                                );
                                return kind;
                            }
                            if is_borrowed {
                                self.diagnose(
                                    "MoveWhileBorrowed",
                                    format!(
                                        "cannot move {root_owned}.{path} while a live local reference borrows {root_owned}"
                                    ),
                                );
                            }
                            let mut moved_depth = None;
                            if let Some(binding) = self.bindings.get_mut(&root_owned) {
                                moved_depth = Some(binding.decl_depth);
                                binding.moved_fields.insert(path.clone());
                            }
                            if let Some(d) = moved_depth {
                                self.record_try_move(&root_owned, d, Some(&path));
                            }
                        }
                        return kind;
                    }
                }
                let parent = self.expr(base, false);
                let kind = self.field_kind(&parent, name);
                if !matches!(
                    base.as_ref(),
                    Expr::Variable(vname) if vname.starts_with(celc_parser::TUPLE_BINDING_PREFIX)
                ) {
                    self.finish_projection(expression, &kind, consume);
                }
                kind
            }
            Expr::Group(inner) => self.expr(inner, consume),
            Expr::Unary { operator, operand } => match operator.as_str() {
                op if celc_parser::list_patterns::pack_word_endian(op).is_some() => {
                    self.expr(operand, false);
                    Kind::Bytes
                }
                op if celc_parser::list_patterns::is_to_u64_bits(op) => {
                    self.expr(operand, false);
                    Kind::Copy
                }
                "&" => {
                    match Self::borrowed_root(operand) {
                        None => self.diagnose(
                            "BorrowTemporary",
                            "cannot borrow a temporary expression before typed MIR lifetime lowering",
                        ),
                        Some(name) if !self.bindings.contains_key(name) && name != "state" => self
                            .diagnose(
                                "BorrowUnknownRoot",
                                format!("cannot establish a lexical lifetime for borrow of {name}"),
                            ),
                        Some("state") if !self.bindings.contains_key("state") => self.diagnose(
                            "BorrowActorState",
                            "versioned Actor state cannot be referenced outside an owned snapshot",
                        ),
                        _ => {}
                    }
                    self.expr(operand, false);
                    Kind::Borrow
                }
                "await" => {
                    if self.bindings.iter().any(|(owner, value)| {
                        if value.borrowed_view {
                            Self::has_borrow(&value.kind)
                                && !value.moved
                                && self.is_view_live_now(owner, value.decl_depth)
                        } else {
                            value.is_active_borrow()
                                || (Self::has_borrow(&value.kind) && !value.moved)
                        }
                    }) {
                        self.diagnose(
                            "BorrowAcrossSuspend",
                            "borrowed references cannot survive an await suspension",
                        );
                    }
                    if self.contains_borrow(operand) {
                        self.diagnose(
                            "BorrowIntoAwait",
                            "await effect arguments cannot retain temporary or captured references",
                        );
                    }
                    if !self.bindings.contains_key("state") && Self::contains_actor_state(operand)
                    {
                        self.diagnose(
                            "ActorStateAcrossSuspend",
                            "Actor state must be read into canonical owned values before await",
                        );
                    }
                    self.expr(operand, true)
                }
                "try" => match self.expr(operand, true) {
                    Kind::Copy => Kind::Copy,
                    Kind::Option(value) | Kind::Result(value, _) => *value,
                    _ => Kind::Owned,
                },
                _ => {
                    self.expr(operand, false);
                    Kind::Copy
                }
            },
            Expr::Call { callee, arguments } => {
                if let Expr::Variable(name) = callee.as_ref() {
                    if is_mutating_collection_builtin(name) {
                        return self.vector_mutation(name, arguments);
                    }
                }
                let callee_path = callee_qualified_name(callee);
                let unsafe_send = matches!(
                    callee.as_ref(),
                    Expr::Variable(name)
                        if name == "send"
                            || name == "spawn"
                            || name == "__cel_proc_send_op"
                            || name.starts_with("__cel_proc_spawn")
                );
                let fn_readonly_params = callee_path
                    .as_deref()
                    .and_then(|name| self.readonly_params.get(name))
                    .cloned();
                if !matches!(callee.as_ref(), Expr::Variable(_)) {
                    let pc = self.push_view_continuation(self.scope_depth, |v| {
                        arguments.iter().any(|a| expr_mentions_ident(a, v))
                    });
                    self.expr(callee, false);
                    self.pop_view_continuation(pc);
                }
                let mut kinds = Vec::new();
                let call_borrow_mark = self.active_call_borrows.len();
                for (arg_idx, argument) in arguments.iter().enumerate() {
                    let builtin_ro = callee_path
                        .as_deref()
                        .is_some_and(|name| is_readonly_builtin_arg(name, arg_idx));
                    let fn_ro = fn_readonly_params
                        .as_ref()
                        .and_then(|flags| flags.get(arg_idx).copied())
                        .unwrap_or(false);
                    let arg_readonly = builtin_ro || fn_ro;
                    let proj_consumes = if consume
                        && arg_idx == 0
                        && callee_path.as_deref().is_some_and(|n| {
                            is_pattern_projection_intrinsic(n)
                                && n != celc_parser::list_patterns::MATCH_INDEXED_TAIL
                                && n != celc_parser::list_patterns::VARIANT_PROBE
                        })
                    {
                        let locals: HashMap<String, Kind> = self
                            .bindings
                            .iter()
                            .map(|(k, b)| (k.clone(), b.kind.clone()))
                            .collect();
                        let out_owned = self.inferred_kind(expression, &locals).is_owned();
                        let from_owned_pattern_temp = Self::borrowed_root(argument)
                            .is_some_and(|r| is_pattern_temp_name(r) && !self.is_borrowed_view_binding(r));
                        out_owned && !from_owned_pattern_temp
                    } else {
                        false
                    };
                    let rest = &arguments[arg_idx + 1..];
                    let pa = self.push_view_continuation(self.scope_depth, |v| {
                        rest.iter().any(|a| expr_mentions_ident(a, v))
                    });
                    let kind = self.expr(argument, !arg_readonly || proj_consumes);
                    self.pop_view_continuation(pa);
                    if arg_readonly
                        && !proj_consumes
                        && kind.is_owned()
                        && arg_idx + 1 < arguments.len()
                    {
                        let mut places = Vec::new();
                        self.collect_uncloned_place_borrows(argument, &mut places);
                        self.active_call_borrows.extend(places);
                    }
                    if unsafe_send && (kind == Kind::Borrow || self.contains_borrow(argument)) {
                        self.diagnose(
                            "NotSend",
                            "borrowed references cannot cross an Actor boundary",
                        );
                    }
                    kinds.push(kind);
                }
                self.active_call_borrows.truncate(call_borrow_mark);
                if let Expr::Variable(name) = callee.as_ref() {
                    if let Some(variant) = self.types.constructor(name) {
                        if arguments.len() == usize::from(variant.payload.is_some()) {
                            return self.nominal_kind(variant.enum_name);
                        }
                        return Kind::Owned;
                    }
                    if matches!(name.as_str(), "str_concat" | "str_slice" | "str_clone" | "to_string" | "__cel_format_values") {
                        return Kind::Owned;
                    }
                    if name == "map_new" {
                        return Kind::Map(Box::new(Kind::Owned), Box::new(Kind::Owned));
                    }
                    if matches!(name.as_str(), "binary_new" | "binary_concat" | "binary_slice") {
                        return Kind::Bytes;
                    }
                    if matches!(
                        name.as_str(),
                        celc_parser::list_patterns::MATCH_INDEXED_TAIL
                            | celc_parser::list_patterns::SEQUENCE_TAIL
                            | celc_parser::list_patterns::MATCH_SUBJECT
                            | celc_parser::list_patterns::VARIANT_PROBE
                            | celc_parser::list_patterns::SEQUENCE_INPUT
                            | "__cel_list_pattern_case_bind"
                            | "__cel_list_pattern_bind"
                    ) {
                        return kinds.into_iter().next().unwrap_or(Kind::Owned);
                    }
                    if name == celc_parser::list_patterns::MATCH_UNWRAP {
                        if let Some((_, vname)) =
                            celc_parser::list_patterns::unwrap_arguments(arguments)
                        {
                            return kinds
                                .into_iter()
                                .next()
                                .unwrap_or(Kind::Owned)
                                .payload(vname, &self.types);
                        }
                        return Kind::Owned;
                    }
                    if matches!(
                        name.as_str(),
                        celc_parser::list_patterns::MATCH_INDEXED_ITEM
                            | celc_parser::list_patterns::SEQUENCE_ITEM
                    ) {
                        return match kinds.into_iter().next() {
                            Some(Kind::Vector(element)) => *element,
                            Some(Kind::Bytes | Kind::Copy) => Kind::Copy,
                            _ => Kind::Owned,
                        };
                    }
                    if name == "map_get" {
                        let value = match kinds.into_iter().next() {
                            Some(Kind::Map(_, value)) => *value,
                            _ => Kind::Owned,
                        };
                        return if value == Kind::Copy {
                            Kind::Copy
                        } else {
                            Kind::Option(Box::new(value))
                        };
                    }
                    if name == "clone" {
                        return kinds.into_iter().next().unwrap_or(Kind::Owned);
                    }
                    if name == "vec_clone" {
                        return kinds
                            .into_iter()
                            .next()
                            .filter(|kind| matches!(kind, Kind::Vector(_)))
                            .unwrap_or(Kind::Vector(Box::new(Kind::Owned)));
                    }
                    if name == "vec_from" {
                        let element = match kinds.into_iter().next() {
                            Some(Kind::Vector(element)) => *element,
                            Some(Kind::Copy | Kind::Bytes) => Kind::Copy,
                            _ => Kind::Owned,
                        };
                        return Kind::Vector(Box::new(element));
                    }
                    if matches!(name.as_str(), "vec_new" | "vec_with_capacity") {
                        return Kind::Vector(Box::new(Kind::Owned));
                    }
                    if name == "Some" && kinds.len() == 1 {
                        let value = kinds.remove(0);
                        return if value == Kind::Copy {
                            Kind::Copy
                        } else {
                            Kind::Option(Box::new(value))
                        };
                    }
                    if matches!(name.as_str(), "Ok" | "Err") && kinds.len() == 1 {
                        let value = kinds.remove(0);
                        return if name == "Ok" {
                            Kind::Result(Box::new(value), Box::new(Kind::Owned))
                        } else {
                            Kind::Result(Box::new(Kind::Owned), Box::new(value))
                        };
                    }
                    if let Some((_, result)) = celc_parser::value_builtins::signature(name) {
                        return Self::ty(&result, &self.types);
                    }
                    if let Some(kind) = self.returns.get(name) {
                        return kind.clone();
                    }
                    if is_scalar_result_readonly_builtin(name) {
                        return Kind::Copy;
                    }
                }
                if let Some(qname) = callee_path.as_deref() {
                    if let Some((_, result)) = celc_parser::value_builtins::signature(qname) {
                        return Self::ty(&result, &self.types);
                    }
                }
                Kind::Owned
            }
            Expr::Binary {
                operator,
                left,
                right,
            } => {
                if matches!(operator.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=") {
                    let vector_root = if Self::assigned_local(left).is_none() {
                        Self::borrowed_root(left)
                            .filter(|name| self.bindings.contains_key(*name))
                            .map(str::to_owned)
                    } else {
                        None
                    };
                    let reserved = vector_root
                        .as_ref()
                        .is_some_and(|name| self.begin_vector_mutation_place(Some(left), name));
                    let roots = self.borrow_roots(right);
                    let scan_lhs_after = Self::assigned_local(left).is_none()
                        && !(operator == "=" && field_path(left).is_some());
                    let pr = if scan_lhs_after {
                        self.push_view_continuation(self.scope_depth, |v| expr_mentions_ident(left, v))
                    } else {
                        false
                    };
                    let rhs = self.expr(right, true);
                    self.pop_view_continuation(pr);
                    let mut field_reinit = false;
                    if let Some(name) = Self::assigned_local(left) {
                        if self.is_borrowed_view_binding(name)
                            || self.live_borrow_of(name)
                            || self.reserved_mutations.contains(name)
                            || self.has_call_borrow_conflict(name, None)
                        {
                            self.diagnose(
                                "AssignWhileBorrowed",
                                format!("cannot reassign {name} while a local reference borrows it"),
                            );
                        }
                        if let Some(existing) = self.bindings.get_mut(name) {
                            if operator != "=" && existing.moved {
                                self.diagnose(
                                    "UseAfterMove",
                                    format!("compound assignment to moved value {name}"),
                                );
                            } else {
                                if rhs == Kind::Borrow
                                    || !matches!(
                                        existing.kind,
                                        Kind::Option(_)
                                            | Kind::Result(_, _)
                                            | Kind::Vector(_)
                                            | Kind::Map(_, _)
                                            | Kind::Nominal(_)
                                    )
                                {
                                    existing.kind = rhs.clone();
                                }
                                let do_move = consume && existing.kind.is_owned();
                                let decl_depth = existing.decl_depth;
                                existing.moved = do_move;
                                existing.moved_fields.clear();
                                let _ = (do_move, decl_depth);
                                existing.borrowed_view = false;
                                existing.borrowed_from = if Self::has_borrow(&rhs) {
                                    roots
                                } else {
                                    Vec::new()
                                };
                            }
                        } else if operator == "=" && name != "_" {
                            self.bindings.insert(
                                name.to_owned(),
                                Binding {
                                    kind: rhs.clone(),
                                    moved: consume && rhs.is_owned(),
                                    moved_fields: HashSet::new(),
                                    borrowed_from: if Self::has_borrow(&rhs) {
                                        roots
                                    } else {
                                        Vec::new()
                                    },
                                    borrowed_view: false,
                                    decl_depth: self.scope_depth,
                                },
                            );
                        }
                    } else if operator == "=" && field_path(left).is_some() {
                        field_reinit = true;
                        let (root, path) = field_path(left).unwrap();
                        let root = root.to_owned();
                        if self.is_borrowed_view_binding(&root)
                            || self.live_borrow_of(&root)
                            || self.has_call_borrow_conflict(&root, Some(&path))
                        {
                            self.diagnose(
                                "AssignWhileBorrowed",
                                format!("cannot mutate {root} while a local reference borrows it"),
                            );
                        }
                        if let Some(existing) = self.bindings.get_mut(&root) {
                            let ancestor_moved =
                                existing.moved_fields.iter().any(|existing_path| {
                                    path.len() > existing_path.len()
                                        && path.starts_with(existing_path.as_str())
                                        && path.as_bytes()[existing_path.len()] == b'.'
                                });
                            if existing.moved {
                                self.diagnose(
                                    "UseAfterMove",
                                    format!("use of moved value: {root}"),
                                );
                            } else if ancestor_moved {
                                self.diagnose(
                                    "UseAfterMove",
                                    format!(
                                        "cannot assign field {root}.{path} through moved parent field"
                                    ),
                                );
                            } else {
                                existing.moved_fields.retain(|existing_path| {
                                    !(existing_path == &path
                                        || (existing_path.len() > path.len()
                                            && existing_path.starts_with(&path)
                                            && existing_path.as_bytes()[path.len()] == b'.'))
                                });
                            }
                        }
                    } else {
                        if let Some(root) = Self::borrowed_root(left) {
                            if self.is_borrowed_view_binding(root) || self.live_borrow_of(root) {
                                self.diagnose(
                                    "AssignWhileBorrowed",
                                    format!(
                                        "cannot mutate {root} while a local reference borrows it"
                                    ),
                                );
                            }
                        }
                        self.expr(left, false);
                    }
                    if let Some(name) = vector_root {
                        if !field_reinit {
                            self.expr(&Expr::Variable(name.clone()), false);
                        }
                        if reserved {
                            self.reserved_mutations.remove(&name);
                        }
                    }
                    return rhs;
                }
                if operator == "&&" || operator == "||" {
                    fn constant(expr: &Expr) -> Option<bool> {
                        match expr {
                            Expr::Boolean(value) => Some(*value),
                            Expr::Group(inner) => constant(inner),
                            _ => None,
                        }
                    }
                    let pl = self.push_view_continuation(self.scope_depth, |v| expr_mentions_ident(right, v));
                    self.expr(left, false);
                    self.pop_view_continuation(pl);
                    match constant(left) {
                        Some(value) => {
                            if value == (operator == "&&") {
                                self.expr(right, false);
                            }
                        }
                        None => {
                            let skipped = self.bindings.clone();
                            self.expr(right, false);
                            self.merge(skipped);
                        }
                    }
                    return Kind::Copy;
                }
                let pl = self.push_view_continuation(self.scope_depth, |v| expr_mentions_ident(right, v));
                let lhs = self.expr(left, false);
                self.pop_view_continuation(pl);
                let rhs = self.expr(right, false);
                if matches!(
                    operator.as_str(),
                    "==" | "!=" | "<" | ">" | "<=" | ">=" | "=:=" | "=/="
                ) || lhs == Kind::Copy && rhs == Kind::Copy
                {
                    Kind::Copy
                } else {
                    Kind::Owned
                }
            }
        }
    }

    fn union(target: &mut HashMap<String, Binding>, other: &HashMap<String, Binding>) {
        for (name, binding) in target {
            if let Some(after) = other.get(name) {
                binding.moved |= after.moved;
                binding
                    .moved_fields
                    .extend(after.moved_fields.iter().cloned());
                if after.kind == Kind::Borrow || after.borrowed_view {
                    if after.kind == Kind::Borrow {
                        binding.kind = Kind::Borrow;
                    } else {
                        binding.borrowed_view = true;
                    }
                    for root in &after.borrowed_from {
                        if !binding.borrowed_from.contains(root) {
                            binding.borrowed_from.push(root.clone());
                        }
                    }
                }
            }
        }
    }

    fn merge(&mut self, other: HashMap<String, Binding>) {
        Self::union(&mut self.bindings, &other);
    }

    fn statements(&mut self, body: &[Statement]) -> bool {
        self.statements_with_tail(body, None, false)
    }

    fn statements_with_tail(
        &mut self,
        body: &[Statement],
        tail: Option<&Statement>,
        tail_consumes: bool,
    ) -> bool {
        for (index, statement) in body.iter().enumerate() {
            if self.fuel == 0 {
                self.diagnose(
                    "OwnershipAnalysisLimit",
                    "ownership CFG traversal exceeded the per-function safety budget",
                );
                return false;
            }
            self.fuel -= 1;
            let rest = &body[index + 1..];
            let pushed = self.push_view_continuation(self.scope_depth, |v| {
                stmts_mention_ident(rest, v) || tail.is_some_and(|t| stmt_mentions_ident(t, v))
            });
            let mut handled_readonly_tmp = false;
            if let Statement::Let { name, ty, value } = statement {
                if self.is_pattern_view_candidate(name, value) {
                    let mut locals: HashMap<String, Kind> = self
                        .bindings
                        .iter()
                        .map(|(k, b)| (k.clone(), b.kind.clone()))
                        .collect();
                    let probe_kind = ty
                        .as_ref()
                        .map(|t| Self::ty(t, &self.types))
                        .unwrap_or_else(|| self.inferred_kind(value, &locals));
                    locals.insert(name.clone(), probe_kind);
                    if local_is_strictly_readonly_in_scope(
                        name,
                        &locals,
                        rest,
                        tail,
                        tail_consumes,
                        false,
                        &self.readonly_params,
                        &self.suspending_fns,
                        &self.returns,
                        &self.types,
                    ) {
                        let roots = self.borrow_roots(value);
                        let inferred = self.expr(value, false);
                        let borrowed = inferred == Kind::Borrow;
                        let declared = ty
                            .as_ref()
                            .map(|ty| Self::ty(ty, &self.types))
                            .unwrap_or(inferred);
                        let kind = if borrowed { Kind::Borrow } else { declared };
                        if self.bindings.contains_key(name) {
                            self.diagnose(
                                "DuplicateBinding",
                                format!("shadowing requires an explicit scope: {name}"),
                            );
                        }
                        let view_roots = if Self::has_borrow(&kind) && !roots.is_empty() {
                            roots
                        } else if kind.is_owned() {
                            Self::borrowed_root(value)
                                .filter(|r| {
                                    self.bindings.contains_key(*r)
                                        && !self.is_unborrowed_pattern_temp(r)
                                })
                                .map(|r| self.root_closure_for(r))
                                .unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let is_view = !Self::has_borrow(&kind) && kind.is_owned() && !view_roots.is_empty();
                        self.bindings.insert(
                            name.clone(),
                            Binding {
                                kind,
                                moved: false,
                                moved_fields: HashSet::new(),
                                borrowed_from: view_roots,
                                borrowed_view: is_view,
                                decl_depth: self.scope_depth,
                            },
                        );
                        handled_readonly_tmp = true;
                    }
                }
            }
            let cont = if handled_readonly_tmp {
                true
            } else {
                self.statement(statement)
            };
            self.pop_view_continuation(pushed);
            if !cont {
                return false;
            }
        }
        true
    }

    fn block(&mut self, body: &[Statement]) -> bool {
        let original = self.bindings.clone();
        self.scope_depth += 1;
        let live = self.statements(body);
        self.scope_depth -= 1;
        let after = self.bindings.clone();
        if live {
            let visible = original.keys().cloned().collect::<HashSet<_>>();
            self.warn_escaping_roots(&after, &visible);
        }
        self.bindings = original
            .into_iter()
            .map(|(name, old)| {
                let state = if live {
                    after.get(&name).cloned().unwrap_or(old)
                } else {
                    old
                };
                (name, state)
            })
            .collect();
        live
    }

    fn statement(&mut self, statement: &Statement) -> bool {
        match statement {
            Statement::Let { name, ty, value } => {
                let roots = self.borrow_roots(value);
                let inferred = self.expr(value, true);
                let borrowed = inferred == Kind::Borrow;
                let declared = ty
                    .as_ref()
                    .map(|ty| Self::ty(ty, &self.types))
                    .unwrap_or(inferred);
                let kind = if borrowed { Kind::Borrow } else { declared };
                if self.bindings.contains_key(name) {
                    self.diagnose(
                        "DuplicateBinding",
                        format!("shadowing requires an explicit scope: {name}"),
                    );
                }
                self.bindings.insert(
                    name.clone(),
                    Binding {
                        kind: kind.clone(),
                        moved: false,
                        moved_fields: HashSet::new(),
                        borrowed_from: if kind == Kind::Borrow {
                            roots
                        } else {
                            Vec::new()
                        },
                        borrowed_view: false,
                        decl_depth: self.scope_depth,
                    },
                );
                true
            }
            Statement::Return(value) => {
                if let Some(value) = value {
                    let kind = self.expr(value, true);
                    if kind == Kind::Borrow || self.contains_borrow(value) {
                        self.diagnose(
                            "EscapingBorrow",
                            "cannot return an Actor-local borrowed reference",
                        );
                    }
                }
                false
            }
            Statement::Expr(expression) => {
                if let Expr::Try(t) = expression {
                    return self.scan_try(t, None).0;
                }
                self.expr(expression, false);
                !expr_diverges_ownership(expression)
            }
            Statement::Block(body) => self.block(body),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                let p = self.push_view_continuation(self.scope_depth, |v| {
                    stmts_mention_ident(then_body, v) || stmts_mention_ident(else_body, v)
                });
                self.expr(condition, false);
                self.pop_view_continuation(p);
                let initial = self.bindings.clone();
                let yes_live = self.block(then_body);
                let yes = self.bindings.clone();
                self.bindings = initial;
                let no_live = self.block(else_body);
                let no = self.bindings.clone();
                self.bindings = if yes_live { yes } else { no.clone() };
                if yes_live && no_live {
                    self.merge(no);
                }
                yes_live || no_live
            }
            Statement::While { condition, body } => {
                let initial = self.bindings.clone();
                let mut header = initial.clone();
                let mut exit: Option<HashMap<String, Binding>> = None;
                let visible: HashSet<String> = initial.keys().cloned().collect();
                let max_passes = initial
                    .len()
                    .saturating_mul(initial.len().saturating_add(3))
                    .saturating_add(4)
                    .min(256);
                let mut converged = false;
                for _ in 0..max_passes {
                    self.bindings = header.clone();
                    let p_loop = self.push_view_continuation(self.scope_depth, |v| {
                        expr_mentions_ident(condition, v) || stmts_mention_ident(body, v)
                    });
                    self.expr(condition, false);
                    let after_condition = self.bindings.clone();
                    let mut next_exit = after_condition.clone();
                    if let Some(previous_exit) = &exit {
                        Self::union(&mut next_exit, previous_exit);
                    }
                    self.loops.push(LoopExits {
                        visible: visible.clone(),
                        breaks: Vec::new(),
                        continues: Vec::new(),
                    });
                    self.bindings = after_condition;
                    let body_live = self.block(body);
                    self.pop_view_continuation(p_loop);
                    let body_exit = self.bindings.clone();
                    if body_live {
                        self.warn_escaping_roots(&body_exit, &visible);
                    }
                    let frame = self
                        .loops
                        .pop()
                        .expect("ownership while loop frame balanced");
                    let mut next_header = initial.clone();
                    if body_live {
                        Self::union(&mut next_header, &body_exit);
                    }
                    for state in &frame.continues {
                        Self::union(&mut next_header, state);
                    }
                    for state in &frame.breaks {
                        Self::union(&mut next_exit, state);
                    }
                    if next_header == header && exit.as_ref() == Some(&next_exit) {
                        exit = Some(next_exit);
                        converged = true;
                        break;
                    }
                    header = next_header;
                    exit = Some(next_exit);
                }
                if !converged {
                    self.diagnose(
                        "OwnershipLoopAnalysisLimit",
                        "while loop move/borrow analysis did not converge within its safety budget",
                    );
                }
                self.bindings = exit.unwrap_or(initial);
                true
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                let p_iter = self.push_view_continuation(self.scope_depth, |v| {
                    stmts_mention_ident(body, v)
                });
                let source = self.expr(iterable, false);
                self.pop_view_continuation(p_iter);
                let element = match source {
                    Kind::Copy => Kind::Copy,
                    Kind::Vector(element) => *element,
                    _ => Kind::Owned,
                };
                let initial = self.bindings.clone();
                let visible: HashSet<String> = initial.keys().cloned().collect();
                let bind_item = name != "_";
                if bind_item && visible.contains(name) {
                    self.diagnose(
                        "DuplicateBinding",
                        format!("for binding shadows existing local {name}"),
                    );
                }
                let mut header = initial.clone();
                let mut exit = initial.clone();
                let max_passes = initial
                    .len()
                    .saturating_mul(initial.len().saturating_add(3))
                    .saturating_add(4)
                    .min(256);
                let mut converged = false;
                for _ in 0..max_passes {
                    self.bindings = header.clone();
                    Self::union(&mut exit, &header);
                    self.loops.push(LoopExits {
                        visible: visible.clone(),
                        breaks: Vec::new(),
                        continues: Vec::new(),
                    });
                    if bind_item {
                        let mut b = Binding::owned_or_copy(element.clone());
                        b.decl_depth = self.scope_depth + 1;
                        self.bindings.insert(name.clone(), b);
                    }
                    let p_for = self.push_view_continuation(self.scope_depth, |v| {
                        stmts_mention_ident(body, v)
                    });
                    let body_live = self.block(body);
                    self.pop_view_continuation(p_for);
                    let body_exit = self.bindings.clone();
                    if body_live {
                        self.warn_escaping_roots(&body_exit, &visible);
                    }
                    let frame = self.loops.pop().expect("ownership for loop frame balanced");
                    let mut next = initial.clone();
                    if body_live {
                        Self::union(&mut next, &body_exit);
                    }
                    for state in &frame.continues {
                        Self::union(&mut next, state);
                    }
                    for state in &frame.breaks {
                        Self::union(&mut exit, state);
                    }
                    if next == header {
                        converged = true;
                        break;
                    }
                    header = next;
                }
                if !converged {
                    self.diagnose(
                        "OwnershipLoopAnalysisLimit",
                        "for loop move/borrow analysis did not converge within its safety budget",
                    );
                }
                self.bindings = exit;
                true
            }
            Statement::Break | Statement::Continue => {
                let Some(visible) = self.loops.last().map(|frame| frame.visible.clone()) else {
                    self.diagnose(
                        "LoopControlOutsideLoop",
                        "break/continue outside while or for loop",
                    );
                    return false;
                };
                let current = self.bindings.clone();
                self.warn_escaping_roots(&current, &visible);
                let frame = self.loops.last_mut().expect("enclosing loop exists");
                if matches!(statement, Statement::Break) {
                    frame.breaks.push(current);
                } else {
                    frame.continues.push(current);
                }
                false
            }
            Statement::Match { scrutinee, arms } => self.scan_match(scrutinee, arms, None).0,
        }
    }

    fn scan_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        consume: Option<bool>,
    ) -> (bool, Kind) {
        // Attempt root-frozen read-only match first ONLY when scrutinee itself yields an Owned value
        // from a live owned local/field path and every arm's bound Owned payload passes linear
        // read-only pre-verification (preventing O(2^K) backtracking on nested binary/consuming cases).
        if let Some(root_name) = Self::borrowed_root(scrutinee) {
            if !self.is_unborrowed_pattern_temp(root_name)
                && self
                    .bindings
                    .get(root_name)
                    .is_some_and(|b| b.kind.is_owned() && !b.moved)
            {
                let locals: HashMap<String, Kind> = self
                    .bindings
                    .iter()
                    .map(|(k, b)| (k.clone(), b.kind.clone()))
                    .collect();
                let scrut_kind = self.inferred_kind(scrutinee, &locals);
                if scrut_kind.is_owned() {
                    let tail_escapes = consume == Some(true);
                    let arms_readonly_ok = arms.iter().all(|arm| {
                        if let celc_parser::Pattern::Variant {
                            name,
                            binding: Some(b),
                        } = &arm.pattern
                        {
                            if b != "_" {
                                let pkind = scrut_kind.payload(name, &self.types);
                                if pkind.is_owned() {
                                    let mut arm_locals = locals.clone();
                                    arm_locals.insert(b.clone(), pkind);
                                    return local_is_strictly_readonly_in_scope(
                                        b,
                                        &arm_locals,
                                        &arm.body,
                                        None,
                                        tail_escapes,
                                        false,
                                        &self.readonly_params,
                                        &self.suspending_fns,
                                        &self.returns,
                                        &self.types,
                                    );
                                }
                            }
                        }
                        true
                    });
                    if arms_readonly_ok {
                        let mut trial = self.clone();
                        let base_errors = trial.errors.len();
                        let root_owned = root_name.to_owned();
                        let trial_outcome =
                            trial.scan_match_with_mode(scrutinee, arms, consume, Some(&root_owned));
                        if trial.errors.len() == base_errors {
                            *self = trial;
                            return trial_outcome;
                        }
                        self.fuel = trial.fuel;
                    }
                }
            }
        }
        self.scan_match_with_mode(scrutinee, arms, consume, None)
    }

    fn scan_match_with_mode(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        consume: Option<bool>,
        borrow_root: Option<&str>,
    ) -> (bool, Kind) {
        let p_scrut = self.push_view_continuation(self.scope_depth, |v| {
            arms.iter().any(|a| stmts_mention_ident(&a.body, v))
        });
        let scrutinee_kind = self.expr(scrutinee, borrow_root.is_none());
        self.pop_view_continuation(p_scrut);
        let initial = self.bindings.clone();
        let root_closure = borrow_root.map(|r| self.root_closure_for(r));
        let mut live: Option<HashMap<String, Binding>> = None;
        let mut result = None;
        for arm in arms {
            self.bindings = initial.clone();
            self.scope_depth += 1;
            let arm_depth = self.scope_depth;
            let mut shadowed_pattern_binding: Option<(String, Binding)> = None;
            if let celc_parser::Pattern::Variant {
                name,
                binding: Some(binding),
            } = &arm.pattern
            {
                if binding != "_" {
                    if let Some(prev) = initial.get(binding) {
                        shadowed_pattern_binding = Some((binding.clone(), prev.clone()));
                    }
                    let payload_kind = scrutinee_kind.payload(name, &self.types);
                    let is_view = root_closure.is_some() && payload_kind.is_owned();
                    self.bindings.insert(
                        binding.clone(),
                        Binding {
                            kind: payload_kind,
                            moved: false,
                            moved_fields: HashSet::new(),
                            borrowed_from: if is_view {
                                root_closure.clone().unwrap_or_default()
                            } else {
                                Vec::new()
                            },
                            borrowed_view: is_view,
                            decl_depth: arm_depth,
                        },
                    );
                }
            }
            let continues = if let (Some(consume_tail), Some((last @ Statement::Expr(value), prefix))) =
                (consume, arm.body.split_last())
            {
                let continues = self.statements_with_tail(prefix, Some(last), consume_tail);
                if continues {
                    let kind = self.expr(value, consume_tail);
                    if kind == Kind::Borrow {
                        self.diagnose(
                            "EscapingBorrow",
                            "case branches cannot yield borrowed references",
                        );
                    }
                    result = Some(match result {
                        Some(previous) if previous != kind => Kind::Owned,
                        _ => kind,
                    });
                }
                continues
            } else {
                self.block(&arm.body)
            };
            self.scope_depth -= 1;
            if continues {
                let mut visible: HashSet<String> = initial.keys().cloned().collect();
                if let Some((ref sname, _)) = shadowed_pattern_binding {
                    visible.remove(sname);
                }
                let after = self.bindings.clone();
                self.warn_escaping_roots(&after, &visible);
                self.bindings.retain(|name, _| initial.contains_key(name));
                if let Some((sname, prev)) = shadowed_pattern_binding {
                    self.bindings.insert(sname, prev);
                }
                let state = self.bindings.clone();
                if let Some(join) = live.as_mut() {
                    Self::union(join, &state);
                } else {
                    live = Some(state);
                }
            }
        }
        let wildcard = arms
            .iter()
            .any(|arm| matches!(&arm.pattern, celc_parser::Pattern::Wildcard));
        let exhaustive = wildcard
            || (arms
                .iter()
                .any(|arm| matches!(&arm.pattern, celc_parser::Pattern::Bool(true)))
                && arms
                    .iter()
                    .any(|arm| matches!(&arm.pattern, celc_parser::Pattern::Bool(false))))
            || (arms.iter().any(|arm| {
                matches!(&arm.pattern, celc_parser::Pattern::Variant { name, .. } if name == "Some")
            }) && arms.iter().any(|arm| {
                matches!(&arm.pattern, celc_parser::Pattern::Variant { name, .. } if name == "None")
            }))
            || (arms.iter().any(|arm| {
                matches!(&arm.pattern, celc_parser::Pattern::Variant { name, .. } if name == "Ok")
            }) && arms.iter().any(|arm| {
                matches!(&arm.pattern, celc_parser::Pattern::Variant { name, .. } if name == "Err")
            }))
            || self
                .types
                .enum_patterns_complete(arms.iter().filter_map(|arm| match &arm.pattern {
                    celc_parser::Pattern::Variant { name, .. } => Some(name.as_str()),
                    _ => None,
                }));
        if !exhaustive {
            if let Some(join) = live.as_mut() {
                Self::union(join, &initial);
            } else {
                live = Some(initial.clone());
            }
        }
        let continues = live.is_some();
        self.bindings = live.unwrap_or(initial);
        (continues, result.unwrap_or(Kind::Copy))
    }

    fn scan_try(
        &mut self,
        t: &celc_parser::TryCatchExpr,
        consume: Option<bool>,
    ) -> (bool, Kind) {
        let initial = self.bindings.clone();
        let entry_depth = self.scope_depth;
        let visible: HashSet<String> = initial.keys().cloned().collect();
        let apply_tracked_moves = |base: &HashMap<String, Binding>,
                                   moved_vars: &HashSet<String>,
                                   moved_fields: &HashMap<String, HashSet<String>>|
         -> HashMap<String, Binding> {
            let mut out = base.clone();
            for name in moved_vars {
                if let Some(b) = out.get_mut(name) {
                    b.moved = true;
                }
            }
            for (name, fields) in moved_fields {
                if let Some(b) = out.get_mut(name) {
                    b.moved_fields.extend(fields.iter().cloned());
                }
            }
            out
        };

        let p_cont = self.push_view_continuation(entry_depth, |v| {
            t.of_matcher.as_ref().is_some_and(|(s, e)| s != v && expr_mentions_ident(e, v))
                || t.catch_matcher
                    .as_ref()
                    .is_some_and(|(s, _, e)| s != v && expr_mentions_ident(e, v))
                || stmts_mention_ident(&t.after_body, v)
        });

        self.try_move_trackers
            .push((entry_depth, HashSet::new(), HashMap::new()));
        self.scope_depth += 1;
        let body_tail_consume = if t.of_matcher.is_some() {
            Some(true)
        } else {
            consume
        };
        let mut body_kind = Kind::Copy;
        let body_continues = if let (
            Some(consume_tail),
            Some((last @ Statement::Expr(value), prefix)),
        ) = (body_tail_consume, t.body.split_last())
        {
            let cont = self.statements_with_tail(prefix, Some(last), consume_tail);
            if cont {
                let k = self.expr(value, consume_tail);
                if k == Kind::Borrow {
                    self.diagnose(
                        "EscapingBorrow",
                        "try body cannot yield borrowed references",
                    );
                }
                body_kind = k;
                !expr_diverges_ownership(value)
            } else {
                false
            }
        } else {
            self.block(&t.body)
        };
        self.scope_depth -= 1;
        self.pop_view_continuation(p_cont);
        let (_, body_moved_vars, body_moved_fields) = self
            .try_move_trackers
            .pop()
            .expect("try_move_trackers balanced");

        if body_continues {
            let after_b = self.bindings.clone();
            self.warn_escaping_roots(&after_b, &visible);
        }
        self.bindings.retain(|name, _| initial.contains_key(name));
        let post_body_state = self.bindings.clone();

        let mut all_moved_vars = body_moved_vars.clone();
        let mut all_moved_fields = body_moved_fields.clone();
        let mut result: Option<Kind> = None;

        // `of` section (if present; runs only when `body_continues`, and its faults skip sibling `catch`!)
        let (normal_continues, normal_exit_state) = if let Some((of_var, of_expr)) = &t.of_matcher {
            if body_continues {
                let p_of = self.push_view_continuation(entry_depth, |v| {
                    stmts_mention_ident(&t.after_body, v)
                });
                self.try_move_trackers
                    .push((entry_depth, HashSet::new(), HashMap::new()));
                self.bindings = post_body_state;
                self.scope_depth += 1;
                let mut of_binding = Binding::owned_or_copy(body_kind);
                of_binding.decl_depth = self.scope_depth;
                self.bindings.insert(of_var.clone(), of_binding);
                let of_k = self.expr(of_expr, consume.unwrap_or(false));
                if consume.is_some() && of_k == Kind::Borrow {
                    self.diagnose(
                        "EscapingBorrow",
                        "try `of` branches cannot yield borrowed references",
                    );
                }
                let of_cont = !expr_diverges_ownership(of_expr);
                if of_cont && consume.is_some() {
                    result = Some(of_k);
                }
                self.scope_depth -= 1;
                self.pop_view_continuation(p_of);
                let (_, of_mv, of_mf) = self.try_move_trackers.pop().unwrap();
                all_moved_vars.extend(of_mv);
                for (k, v) in of_mf {
                    all_moved_fields.entry(k).or_default().extend(v);
                }
                if of_cont {
                    let mut vis = visible.clone();
                    vis.remove(of_var);
                    let after_of = self.bindings.clone();
                    self.warn_escaping_roots(&after_of, &vis);
                }
                self.bindings.retain(|name, _| initial.contains_key(name));
                if let Some(orig) = initial.get(of_var) {
                    if !visible.contains(of_var) {
                        let _ = orig;
                    }
                }
                (of_cont, self.bindings.clone())
            } else {
                (false, post_body_state)
            }
        } else {
            if body_continues && consume.is_some() {
                result = Some(body_kind);
            }
            (body_continues, post_body_state)
        };

        // `catch` section (enters on fault anywhere inside `t.body`)
        let (catch_continues, catch_exit_state) =
            if let Some((catch_var, has_trace, catch_expr)) = &t.catch_matcher {
                let catch_entry =
                    apply_tracked_moves(&initial, &body_moved_vars, &body_moved_fields);
                let p_catch = self.push_view_continuation(entry_depth, |v| {
                    stmts_mention_ident(&t.after_body, v)
                });
                self.try_move_trackers
                    .push((entry_depth, HashSet::new(), HashMap::new()));
                self.bindings = catch_entry;
                self.scope_depth += 1;
                let tup_kind = if *has_trace {
                    Kind::Tuple(vec![Kind::Copy, Kind::Copy, Kind::Owned])
                } else {
                    Kind::Copy
                };
                let mut cb = Binding::owned_or_copy(tup_kind);
                cb.decl_depth = self.scope_depth;
                self.bindings.insert(catch_var.clone(), cb);
                let ck = self.expr(catch_expr, consume.unwrap_or(false));
                if consume.is_some() && ck == Kind::Borrow {
                    self.diagnose(
                        "EscapingBorrow",
                        "catch branches cannot yield borrowed references",
                    );
                }
                let c_cont = !expr_diverges_ownership(catch_expr);
                if c_cont && consume.is_some() {
                    result = Some(match result {
                        Some(prev) if prev != ck => Kind::Owned,
                        _ => ck,
                    });
                }
                self.scope_depth -= 1;
                self.pop_view_continuation(p_catch);
                let (_, cmv, cmf) = self.try_move_trackers.pop().unwrap();
                all_moved_vars.extend(cmv);
                for (k, v) in cmf {
                    all_moved_fields.entry(k).or_default().extend(v);
                }
                if c_cont {
                    let mut vis = visible.clone();
                    vis.remove(catch_var);
                    let after_c = self.bindings.clone();
                    self.warn_escaping_roots(&after_c, &vis);
                }
                self.bindings.retain(|name, _| initial.contains_key(name));
                (c_cont, self.bindings.clone())
            } else {
                (false, initial.clone())
            };

        // Join normal + catch post-states for normal continuation past `end`
        let mut joined: Option<HashMap<String, Binding>> = None;
        if normal_continues {
            joined = Some(normal_exit_state);
        }
        if catch_continues {
            if let Some(j) = joined.as_mut() {
                Self::union(j, &catch_exit_state);
            } else {
                joined = Some(catch_exit_state);
            }
        }

        // `after` section runs on BOTH normal/early exits AND uncaught faults
        let after_continues = if !t.after_body.is_empty() {
            let mut after_entry =
                apply_tracked_moves(&initial, &all_moved_vars, &all_moved_fields);
            if let Some(j) = &joined {
                Self::union(&mut after_entry, j);
            }
            self.try_move_trackers
                .push((entry_depth, HashSet::new(), HashMap::new()));
            self.bindings = after_entry;
            self.scope_depth += 1;
            let a_cont = self.block(&t.after_body);
            self.scope_depth -= 1;
            let (_, amv, amf) = self.try_move_trackers.pop().unwrap();
            if a_cont {
                let after_a = self.bindings.clone();
                self.warn_escaping_roots(&after_a, &visible);
            }
            self.bindings.retain(|name, _| initial.contains_key(name));
            if let Some(j) = joined.as_mut() {
                *j = apply_tracked_moves(j, &amv, &amf);
                Self::union(j, &self.bindings);
            }
            a_cont
        } else {
            true
        };

        let continues = joined.is_some() && after_continues;
        self.bindings = joined.unwrap_or(initial);
        (continues, result.unwrap_or(Kind::Copy))
    }
}

fn expr_diverges_ownership(expr: &Expr) -> bool {
    match expr {
        Expr::Group(inner) => expr_diverges_ownership(inner),
        Expr::Call { callee, .. } => matches!(
            callee.as_ref(),
            Expr::Variable(n) if celc_parser::is_diverging_exception_intrinsic(n)
        ),
        Expr::Case { arms, .. } => {
            !arms.is_empty()
                && arms.iter().all(|a| {
                    a.body.iter().any(|s| match s {
                        Statement::Return(_) => true,
                        Statement::Expr(e) => expr_diverges_ownership(e),
                        _ => false,
                    })
                })
        }
        _ => false,
    }
}

fn callee_qualified_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Variable(name) => Some(name.clone()),
        Expr::Field { base, name } => Some(format!("{}::{name}", callee_qualified_name(base)?)),
        Expr::Group(inner) => callee_qualified_name(inner),
        _ => None,
    }
}

fn is_mutating_collection_builtin(name: &str) -> bool {
    matches!(
        name,
        "vec_push"
            | "vec_insert"
            | "vec_reserve"
            | "vec_clear"
            | "vec_pop"
            | "vec_remove"
            | "vec_extend"
            | "vec_truncate"
            | "vec_reverse"
            | "vec_swap"
            | "str_push"
            | "str_insert"
            | "str_remove_range"
            | "str_replace_range"
            | "str_truncate"
            | "str_clear"
            | "map_put"
            | "map_remove"
            | "map_clear"
            | "binary_push"
            | "binary_extend"
            | "binary_clear"
    )
}

fn is_pattern_temp_name(name: &str) -> bool {
    name.starts_with(celc_parser::list_patterns::PREFIX)
        || name.starts_with("__cel_tuple_binding_pattern_")
        || name.starts_with("__cel_tuple_binding_verified_")
        || name.starts_with("__cel_tuple_binding_member_")
}

impl Scanner {
    fn is_unborrowed_pattern_temp(&self, name: &str) -> bool {
        (is_pattern_temp_name(name) || name.starts_with(celc_parser::TUPLE_BINDING_PREFIX))
            && !self.is_borrowed_view_binding(name)
    }

    fn is_pattern_view_candidate(&self, name: &str, value: &Expr) -> bool {
        if is_pattern_temp_name(name) {
            return true;
        }
        match value {
            Expr::Group(inner) | Expr::Typed { expression: inner, .. } => {
                self.is_pattern_view_candidate(name, inner)
            }
            Expr::Call { callee, .. } => {
                matches!(callee.as_ref(), Expr::Variable(n) if is_pattern_projection_intrinsic(n))
                    && Self::borrowed_root(value)
                        .is_some_and(|r| !self.is_unborrowed_pattern_temp(r))
            }
            Expr::Field { .. } | Expr::Index { .. } => Self::borrowed_root(value).is_some_and(|r| {
                (is_pattern_temp_name(r) || r.starts_with(celc_parser::TUPLE_BINDING_PREFIX))
                    && self.is_borrowed_view_binding(r)
            }),
            _ => false,
        }
    }
}

fn is_pattern_projection_intrinsic(name: &str) -> bool {
    matches!(
        name,
        celc_parser::list_patterns::MATCH_SUBJECT
            | celc_parser::list_patterns::VARIANT_PROBE
            | celc_parser::list_patterns::MATCH_UNWRAP
            | celc_parser::list_patterns::SCAN
            | celc_parser::list_patterns::SEQUENCE_INPUT
            | celc_parser::list_patterns::MATCH_INDEXED_ITEM
            | celc_parser::list_patterns::SEQUENCE_ITEM
            | celc_parser::list_patterns::MATCH_INDEXED_TAIL
            | celc_parser::list_patterns::SEQUENCE_TAIL
    ) || name == "__cel_list_pattern_case_bind"
        || name == "__cel_list_pattern_bind"
}

fn is_scalar_result_readonly_builtin(name: &str) -> bool {
    matches!(
        name,
        "print"
            | "print_i64"
            | "print_u64"
            | "print_bool"
            | "assert"
            | "throw"
            | "raise"
            | celc_parser::RETHROW_INTRINSIC
            | celc_parser::TRY_CLAUSE_INTRINSIC
            | "len"
            | "str_len"
            | "str_eq"
            | "str_contains"
            | "str_starts_with"
            | "str_ends_with"
            | "str_find"
            | "str_is_empty"
            | "vec_capacity"
            | "vec_is_empty"
            | "vec_len"
            | "map_has"
            | "map_is_empty"
            | "binary_len"
            | "binary_is_empty"
            | "binary_eq"
            | celc_parser::list_patterns::MATCH_SHAPE
            | celc_parser::list_patterns::MATCH_EQUAL
            | celc_parser::list_patterns::SEQUENCE_LEN
            | celc_parser::list_patterns::SEQUENCE_COVERAGE
    )
}

/// Per-parameter read-only contract for compiler builtins and Rust host primitives.
/// Note: `str_concat(left, right)` and `binary_concat(left, right)` consume `left` (`arg_idx == 0`)
/// as the in-place buffer growth target while borrowing `right` (`arg_idx == 1`) strictly read-only.
fn is_dynamic_code_apply(name: &str) -> bool {
    name == celc_parser::runtime_primitives::CODE_APPLY
        || matches!(name, "std::code::apply" | "std_code::apply" | "code::apply")
        || name.ends_with("3_std_4_code__apply")
}

fn is_readonly_builtin_arg(name: &str, _arg_idx: usize) -> bool {
    if is_dynamic_code_apply(name) {
        return false;
    }
    if matches!(name, "str_concat" | "binary_concat") {
        return true;
    }
    if celc_parser::value_builtins::signature(name).is_some()
        || celc_parser::runtime_primitives::is_builtin(name)
        || name.starts_with("__cel_codec_")
        || name.starts_with("__cel_heap_wire_match_")
        || name.starts_with("__cel_heap_match_")
        || name.starts_with("__cel_heap_wire_format_")
        || name.starts_with("__cel_format_")
        || name.starts_with("__cel_proc_tcp_")
    {
        return true;
    }
    if is_scalar_result_readonly_builtin(name) || is_pattern_projection_intrinsic(name) {
        return true;
    }
    matches!(
        name,
        "str_slice"
            | "str_clone"
            | "vec_clone"
            | "vec_from"
            | "vec_get"
            | "clone"
            | "map_get"
            | "map_at"
            | "map_keys"
            | "map_values"
            | "map_entries"
            | "binary_slice"
            | "to_string"
            | "__cel_format_values"
    )
}

/// True iff `name` allocates a fresh, unaliased value/slot (never returning an input's raw
/// non-refcounted Arena handle). Pattern projection intrinsics (`MATCH_UNWRAP`, `MATCH_SUBJECT`, etc.)
/// are intentionally EXCLUDED here because their output aliases the scrutinee handle.
fn is_fresh_snapshot_builtin(name: &str) -> bool {
    if is_dynamic_code_apply(name) {
        return false;
    }
    if celc_parser::value_builtins::signature(name).is_some()
        || celc_parser::runtime_primitives::is_builtin(name)
        || name.starts_with("__cel_codec_")
        || name.starts_with("__cel_heap_wire_match_")
        || name.starts_with("__cel_heap_match_")
        || name.starts_with("__cel_heap_wire_format_")
        || name.starts_with("__cel_format_")
        || name.starts_with("__cel_proc_tcp_")
        || is_scalar_result_readonly_builtin(name)
    {
        return true;
    }
    matches!(
        name,
        "clone"
            | "vec_clone"
            | "str_clone"
            | "vec_from"
            | "str_slice"
            | "binary_slice"
            | "str_concat"
            | "binary_concat"
            | "map_get"
            | "map_at"
            | "map_keys"
            | "map_values"
            | "map_entries"
            | "to_string"
            | "__cel_format_values"
    )
}

fn infer_comprehension_kind(
    output: &ComprehensionOutput,
    qualifiers: &[Qualifier],
    locals: &HashMap<String, Kind>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> Kind {
    let mut locals = locals.clone();
    for qualifier in qualifiers {
        let source = match qualifier {
            Qualifier::Generate { iterable, .. }
            | Qualifier::MapGenerate { iterable, .. }
            | Qualifier::BinaryGenerate { iterable, .. } => {
                infer_expr_kind(iterable, &locals, returns, types)
            }
            Qualifier::Filter(_) => continue,
        };
        let bindings = match qualifier {
            Qualifier::Generate { name, .. } => vec![(
                name.clone(),
                match source {
                    Kind::Copy => Kind::Copy,
                    Kind::Vector(element) => *element,
                    _ => Kind::Owned,
                },
            )],
            Qualifier::MapGenerate { key, value, .. } => {
                let (k, v) = match source {
                    Kind::Map(k, v) => (*k, *v),
                    _ => (Kind::Owned, Kind::Owned),
                };
                vec![(key.clone(), k), (value.clone(), v)]
            }
            Qualifier::BinaryGenerate { name, .. } => vec![(name.clone(), Kind::Copy)],
            Qualifier::Filter(_) => Vec::new(),
        };
        for (name, kind) in bindings {
            if name != "_" && !locals.contains_key(&name) {
                locals.insert(name, kind);
            }
        }
    }
    match output {
        ComprehensionOutput::List(value) => {
            Kind::Vector(Box::new(infer_expr_kind(value, &locals, returns, types)))
        }
        ComprehensionOutput::Map { key, value } => Kind::Map(
            Box::new(infer_expr_kind(key, &locals, returns, types)),
            Box::new(infer_expr_kind(value, &locals, returns, types)),
        ),
        ComprehensionOutput::Binary(_) => Kind::Bytes,
    }
}

fn infer_field_kind(base: &Kind, name: &str, types: &AggregateTypes) -> Kind {
    match base {
        Kind::Copy => Kind::Copy,
        Kind::Nominal(nominal) => types
            .field_type(nominal, name)
            .map(|ty| Scanner::ty(ty, types))
            .unwrap_or(Kind::Owned),
        Kind::Tuple(elements) => elements
            .iter()
            .enumerate()
            .find_map(|(index, kind)| {
                (name == celc_parser::tuple_field(elements.len(), index)).then(|| kind.clone())
            })
            .unwrap_or(Kind::Owned),
        _ => Kind::Owned,
    }
}

fn infer_nominal_kind(name: &str, types: &AggregateTypes) -> Kind {
    if types.is_copy_nominal(name) {
        Kind::Copy
    } else if types.is_valid_nominal(name) {
        Kind::Nominal(name.to_owned())
    } else {
        Kind::Owned
    }
}

fn infer_expr_kind(
    expr: &Expr,
    locals: &HashMap<String, Kind>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> Kind {
    match expr {
        Expr::Try(t) => {
            if let Some((s, of_e)) = &t.of_matcher {
                let mut sub = locals.clone();
                if let Some(Statement::Expr(tail)) = t.body.last() {
                    for st in &t.body[..t.body.len() - 1] {
                        if let Statement::Let { name, ty, value } = st {
                            let k = ty
                                .as_ref()
                                .map(|ty| Scanner::ty(ty, types))
                                .unwrap_or_else(|| infer_expr_kind(value, &sub, returns, types));
                            sub.insert(name.clone(), k);
                        }
                    }
                    let bk = infer_expr_kind(tail, &sub, returns, types);
                    let mut of_loc = locals.clone();
                    of_loc.insert(s.clone(), bk);
                    let k = infer_expr_kind(of_e, &of_loc, returns, types);
                    if !expr_diverges_ownership(of_e) {
                        return k;
                    }
                }
            } else if let Some(Statement::Expr(tail)) = t.body.last() {
                let mut sub = locals.clone();
                for st in &t.body[..t.body.len() - 1] {
                    if let Statement::Let { name, ty, value } = st {
                        let k = ty
                            .as_ref()
                            .map(|ty| Scanner::ty(ty, types))
                            .unwrap_or_else(|| infer_expr_kind(value, &sub, returns, types));
                        sub.insert(name.clone(), k);
                    }
                }
                if !expr_diverges_ownership(tail) {
                    return infer_expr_kind(tail, &sub, returns, types);
                }
            }
            if let Some((s, ht, catch_e)) = &t.catch_matcher {
                let mut c_loc = locals.clone();
                c_loc.insert(
                    s.clone(),
                    if *ht {
                        Kind::Tuple(vec![Kind::Copy, Kind::Copy, Kind::Owned])
                    } else {
                        Kind::Copy
                    },
                );
                return infer_expr_kind(catch_e, &c_loc, returns, types);
            }
            Kind::Copy
        }
        Expr::Case { scrutinee, arms } => {
            let source = infer_expr_kind(scrutinee, locals, returns, types);
            arms.iter()
                .find_map(|arm| {
                    let (Statement::Expr(value), prefix) = arm.body.split_last()? else {
                        return None;
                    };
                    let mut locals = locals.clone();
                    if let celc_parser::Pattern::Variant {
                        name,
                        binding: Some(binding),
                    } = &arm.pattern
                    {
                        locals.insert(binding.clone(), source.payload(name, types));
                    }
                    for statement in prefix {
                        if let Statement::Let { name, ty, value } = statement {
                            let kind = ty
                                .as_ref()
                                .map(|ty| Scanner::ty(ty, types))
                                .unwrap_or_else(|| infer_expr_kind(value, &locals, returns, types));
                            locals.insert(name.clone(), kind);
                        }
                    }
                    Some(infer_expr_kind(value, &locals, returns, types))
                })
                .unwrap_or(Kind::Owned)
        }
        Expr::Typed { ty, .. } => Scanner::ty(ty, types),
        Expr::Integer(_)
        | Expr::UnsignedInteger(_)
        | Expr::WideInteger(_)
        | Expr::Char(_)
        | Expr::Float(_)
        | Expr::Boolean(_)
        | Expr::Atom(_) => Kind::Copy,
        Expr::String(_) => Kind::Owned,
        Expr::BinaryLiteral(_) => Kind::Bytes,
        Expr::Variable(name) => locals.get(name).cloned().unwrap_or_else(|| {
            types
                .constructor(name)
                .map(|variant| infer_nominal_kind(variant.enum_name, types))
                .unwrap_or(Kind::Owned)
        }),
        Expr::Group(inner) => infer_expr_kind(inner, locals, returns, types),
        Expr::Record { name, fields } if name == celc_parser::TUPLE_TYPE => Kind::tuple(
            fields
                .iter()
                .map(|(_, value)| infer_expr_kind(value, locals, returns, types))
                .collect(),
        ),
        Expr::Record { name, .. } => infer_nominal_kind(name, types),
        Expr::Field { base, name } => {
            infer_field_kind(&infer_expr_kind(base, locals, returns, types), name, types)
        }
        Expr::Index { base, .. } => match infer_expr_kind(base, locals, returns, types) {
            Kind::Copy | Kind::Bytes => Kind::Copy,
            Kind::Vector(element) => *element,
            _ => Kind::Owned,
        },
        Expr::Slice { base, .. } => match infer_expr_kind(base, locals, returns, types) {
            Kind::Copy => Kind::Copy,
            Kind::Vector(element) => Kind::Vector(element),
            Kind::Bytes => Kind::Bytes,
            _ => Kind::Owned,
        },
        Expr::Array(values) => {
            let mut elem_kind = Kind::Copy;
            let mut all_copy = true;
            for (i, value) in values.iter().enumerate() {
                let k = infer_expr_kind(value, locals, returns, types);
                if i == 0 || elem_kind == Kind::Copy {
                    elem_kind = k.clone();
                }
                all_copy &= k == Kind::Copy;
            }
            if all_copy {
                Kind::Copy
            } else {
                Kind::Vector(Box::new(elem_kind))
            }
        }
        Expr::MapLiteral(entries) => entries
            .first()
            .map(|(key, value)| {
                Kind::Map(
                    Box::new(infer_expr_kind(key, locals, returns, types)),
                    Box::new(infer_expr_kind(value, locals, returns, types)),
                )
            })
            .unwrap_or(Kind::Map(Box::new(Kind::Owned), Box::new(Kind::Owned))),
        Expr::Comprehension { output, qualifiers } => {
            infer_comprehension_kind(output, qualifiers, locals, returns, types)
        }
        Expr::Unary { operator, operand } => match operator.as_str() {
            op if celc_parser::list_patterns::pack_word_endian(op).is_some() => Kind::Bytes,
            "await" => infer_expr_kind(operand, locals, returns, types),
            "&" => Kind::Borrow,
            "try" => match infer_expr_kind(operand, locals, returns, types) {
                Kind::Copy => Kind::Copy,
                Kind::Option(value) | Kind::Result(value, _) => *value,
                _ => Kind::Owned,
            },
            _ => Kind::Copy,
        },
        Expr::Binary {
            operator,
            left,
            right,
        } => {
            if matches!(operator.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=") {
                return infer_expr_kind(left, locals, returns, types);
            }
            if matches!(
                operator.as_str(),
                "==" | "!=" | "<" | ">" | "<=" | ">=" | "&&" | "||" | "=:=" | "=/="
            ) || (infer_expr_kind(left, locals, returns, types) == Kind::Copy
                && infer_expr_kind(right, locals, returns, types) == Kind::Copy)
            {
                Kind::Copy
            } else {
                Kind::Owned
            }
        }
        Expr::Call { callee, arguments } => {
            let qname = callee_qualified_name(callee);
            if let Some(qn) = qname.as_deref() {
                if let Some((_, result)) = celc_parser::value_builtins::signature(qn) {
                    return Scanner::ty(&result, types);
                }
            }
            let Expr::Variable(name) = callee.as_ref() else {
                return Kind::Owned;
            };
            if let Some(variant) = types.constructor(name) {
                return infer_nominal_kind(variant.enum_name, types);
            }
            let first = || {
                arguments
                    .first()
                    .map(|value| infer_expr_kind(value, locals, returns, types))
                    .unwrap_or(Kind::Owned)
            };
            match name.as_str() {
                "clone" => first(),
                "str_concat" | "str_slice" | "str_clone" | "str_remove_range" | "to_string"
                | "__cel_format_values" => Kind::Owned,
                "vec_new" | "vec_with_capacity" => Kind::Vector(Box::new(Kind::Owned)),
                "vec_from" => {
                    let element = match first() {
                        Kind::Vector(element) => *element,
                        Kind::Copy | Kind::Bytes => Kind::Copy,
                        _ => Kind::Owned,
                    };
                    Kind::Vector(Box::new(element))
                }
                "vec_clone" => first(),
                "vec_pop" | "vec_remove" => {
                    let element = match first() {
                        Kind::Vector(element) => *element,
                        _ => Kind::Owned,
                    };
                    if name == "vec_remove" {
                        element
                    } else if element == Kind::Copy {
                        Kind::Copy
                    } else {
                        Kind::Option(Box::new(element))
                    }
                }
                "map_new" => Kind::Map(Box::new(Kind::Owned), Box::new(Kind::Owned)),
                "map_at" => match first() {
                    Kind::Map(k, v) => Kind::tuple(vec![*k, *v]),
                    _ => Kind::Owned,
                },
                "map_get" | "map_remove" => {
                    let value = match first() {
                        Kind::Map(_, value) => *value,
                        _ => Kind::Owned,
                    };
                    if value == Kind::Copy {
                        Kind::Copy
                    } else {
                        Kind::Option(Box::new(value))
                    }
                }
                "binary_new" | "binary_concat" | "binary_slice" => Kind::Bytes,
                celc_parser::list_patterns::MATCH_INDEXED_TAIL
                | celc_parser::list_patterns::SEQUENCE_TAIL
                | celc_parser::list_patterns::MATCH_SUBJECT
                | celc_parser::list_patterns::VARIANT_PROBE
                | celc_parser::list_patterns::SEQUENCE_INPUT
                | "__cel_list_pattern_case_bind"
                | "__cel_list_pattern_bind" => first(),
                celc_parser::list_patterns::MATCH_INDEXED_ITEM
                | celc_parser::list_patterns::SEQUENCE_ITEM => match first() {
                    Kind::Vector(element) => *element,
                    Kind::Bytes | Kind::Copy => Kind::Copy,
                    _ => Kind::Owned,
                },
                celc_parser::list_patterns::MATCH_UNWRAP => {
                    if let Some((arg, vname)) =
                        celc_parser::list_patterns::unwrap_arguments(arguments)
                    {
                        infer_expr_kind(arg, locals, returns, types).payload(vname, types)
                    } else {
                        Kind::Owned
                    }
                }
                "Some" => {
                    let value = first();
                    if value == Kind::Copy {
                        Kind::Copy
                    } else {
                        Kind::Option(Box::new(value))
                    }
                }
                "Ok" => Kind::Result(Box::new(first()), Box::new(Kind::Owned)),
                "Err" => Kind::Result(Box::new(Kind::Owned), Box::new(first())),
                n if is_scalar_result_readonly_builtin(n) || is_mutating_collection_builtin(n) => {
                    Kind::Copy
                }
                _ => returns.get(name).cloned().unwrap_or(Kind::Owned),
            }
        }
    }
}

fn expr_produces_tainted_alias(
    expr: &Expr,
    tainted: &HashSet<String>,
    locals: &HashMap<String, Kind>,
    readonly_map: &HashMap<String, Vec<bool>>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> bool {
    if infer_expr_kind(expr, locals, returns, types) == Kind::Copy {
        return false;
    }
    match expr {
        Expr::Variable(name) => tainted.contains(name),
        Expr::Group(inner) | Expr::Typed { expression: inner, .. } => {
            expr_produces_tainted_alias(inner, tainted, locals, readonly_map, returns, types)
        }
        Expr::Field { base, .. } | Expr::Index { base, .. } | Expr::Slice { base, .. } => {
            expr_produces_tainted_alias(base, tainted, locals, readonly_map, returns, types)
        }
        Expr::Unary { operand, .. } => {
            expr_produces_tainted_alias(operand, tainted, locals, readonly_map, returns, types)
        }
        Expr::Binary {
            operator,
            right,
            ..
        } => {
            if matches!(operator.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=") {
                expr_produces_tainted_alias(right, tainted, locals, readonly_map, returns, types)
            } else {
                // Non-assignment binary operators produce either `Copy` scalars/booleans or
                // fresh `Op::TextConcat` / `Op::BinaryConcat` buffers (guarded by `FunctionAliasFacts`
                // whenever `left` aliases a borrowed parameter or live root), matching `str_concat`.
                false
            }
        }
        Expr::Case { arms, .. } => arms.iter().any(|arm| {
            arm.body.last().is_some_and(|stmt| {
                stmt_tail_produces_tainted_alias(
                    stmt,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                )
            })
        }),
        Expr::Try(t) => {
            let body_tainted = t.body.last().is_some_and(|stmt| {
                stmt_tail_produces_tainted_alias(
                    stmt,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                )
            });
            let of_tainted = t.of_matcher.as_ref().is_some_and(|(s, e)| {
                let mut sub_t = tainted.clone();
                if body_tainted {
                    sub_t.insert(s.clone());
                }
                expr_produces_tainted_alias(e, &sub_t, locals, readonly_map, returns, types)
            });
            let catch_tainted = t.catch_matcher.as_ref().is_some_and(|(_, _, e)| {
                expr_produces_tainted_alias(e, tainted, locals, readonly_map, returns, types)
            });
            if t.of_matcher.is_some() {
                of_tainted || catch_tainted
            } else {
                body_tainted || catch_tainted
            }
        }
        Expr::Call { callee, arguments } => {
            if let Some(cname) = callee_qualified_name(callee) {
                if is_fresh_snapshot_builtin(&cname) {
                    return false;
                }
                if let Some(flags) = readonly_map.get(&cname) {
                    // If every tainted argument goes into a currently-proven non-escaping
                    // read-only slot of `cname`, `cname`'s return value cannot alias it.
                    let all_ro = arguments.iter().enumerate().all(|(idx, arg)| {
                        !expr_produces_tainted_alias(
                            arg,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        ) || flags.get(idx).copied().unwrap_or(false)
                    });
                    if all_ro {
                        return false;
                    }
                }
            }
            arguments.iter().any(|arg| {
                expr_produces_tainted_alias(arg, tainted, locals, readonly_map, returns, types)
            })
        }
        Expr::Record { fields, .. } => fields.iter().any(|(_, v)| {
            expr_produces_tainted_alias(v, tainted, locals, readonly_map, returns, types)
        }),
        Expr::Array(vs) | Expr::BinaryLiteral(vs) => vs.iter().any(|v| {
            expr_produces_tainted_alias(v, tainted, locals, readonly_map, returns, types)
        }),
        Expr::MapLiteral(entries) => entries.iter().any(|(_, v)| {
            expr_produces_tainted_alias(v, tainted, locals, readonly_map, returns, types)
        }),
        Expr::Comprehension { output, .. } => match output {
            ComprehensionOutput::List(v) => {
                expr_produces_tainted_alias(v, tainted, locals, readonly_map, returns, types)
            }
            ComprehensionOutput::Map { key, value } => {
                expr_produces_tainted_alias(key, tainted, locals, readonly_map, returns, types)
                    || expr_produces_tainted_alias(
                        value,
                        tainted,
                        locals,
                        readonly_map,
                        returns,
                        types,
                    )
            }
            ComprehensionOutput::Binary(_) => false,
        },
        _ => false,
    }
}

fn stmt_tail_produces_tainted_alias(
    stmt: &Statement,
    tainted: &HashSet<String>,
    locals: &HashMap<String, Kind>,
    readonly_map: &HashMap<String, Vec<bool>>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> bool {
    match stmt {
        Statement::Expr(val) | Statement::Return(Some(val)) => {
            expr_produces_tainted_alias(val, tainted, locals, readonly_map, returns, types)
        }
        Statement::Block(stmts) => stmts.last().is_some_and(|s| {
            stmt_tail_produces_tainted_alias(s, tainted, locals, readonly_map, returns, types)
        }),
        Statement::If {
            then_body,
            else_body,
            ..
        } => {
            then_body.last().is_some_and(|s| {
                stmt_tail_produces_tainted_alias(s, tainted, locals, readonly_map, returns, types)
            }) || else_body.last().is_some_and(|s| {
                stmt_tail_produces_tainted_alias(s, tainted, locals, readonly_map, returns, types)
            })
        }
        Statement::Match { arms, .. } => arms.iter().any(|a| {
            a.body.last().is_some_and(|s| {
                stmt_tail_produces_tainted_alias(s, tainted, locals, readonly_map, returns, types)
            })
        }),
        _ => false,
    }
}

fn collect_locals_and_taint_step(
    stmts: &[Statement],
    tainted: &mut HashSet<String>,
    locals: &mut HashMap<String, Kind>,
    readonly_map: &HashMap<String, Vec<bool>>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> bool {
    let mut changed = false;
    for stmt in stmts {
        match stmt {
            Statement::Let { name, ty, value } => {
                changed |= collect_expr_taint_step(
                    value,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
                let kind = ty
                    .as_ref()
                    .map(|t| Scanner::ty(t, types))
                    .unwrap_or_else(|| infer_expr_kind(value, locals, returns, types));
                changed |= upsert_local_kind(locals, name, kind.clone());
                if kind.is_owned()
                    && expr_produces_tainted_alias(
                        value,
                        tainted,
                        locals,
                        readonly_map,
                        returns,
                        types,
                    )
                    && tainted.insert(name.clone())
                {
                    changed = true;
                }
            }
            Statement::Return(Some(e)) | Statement::Expr(e) => {
                changed |=
                    collect_expr_taint_step(e, tainted, locals, readonly_map, returns, types);
            }
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(b) => {
                changed |= collect_locals_and_taint_step(
                    b,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
            }
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                changed |= collect_expr_taint_step(
                    condition,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
                changed |= collect_locals_and_taint_step(
                    then_body,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
                changed |= collect_locals_and_taint_step(
                    else_body,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
            }
            Statement::While { condition, body } => {
                changed |= collect_expr_taint_step(
                    condition,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
                changed |= collect_locals_and_taint_step(
                    body,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
            }
            Statement::For {
                name,
                iterable,
                body,
            } => {
                changed |= collect_expr_taint_step(
                    iterable,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
                let iter_kind = infer_expr_kind(iterable, locals, returns, types);
                let elem_kind = match iter_kind {
                    Kind::Copy => Kind::Copy,
                    Kind::Vector(el) => *el,
                    _ => Kind::Owned,
                };
                if name != "_" {
                    changed |= upsert_local_kind(locals, name, elem_kind.clone());
                    if elem_kind.is_owned()
                        && expr_produces_tainted_alias(
                            iterable,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        )
                        && tainted.insert(name.clone())
                    {
                        changed = true;
                    }
                }
                changed |= collect_locals_and_taint_step(
                    body,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
            }
            Statement::Match { scrutinee, arms } => {
                changed |= collect_match_taint_step(
                    scrutinee,
                    arms,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
            }
        }
    }
    changed
}

fn collect_match_taint_step(
    scrutinee: &Expr,
    arms: &[MatchArm],
    tainted: &mut HashSet<String>,
    locals: &mut HashMap<String, Kind>,
    readonly_map: &HashMap<String, Vec<bool>>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> bool {
    let mut changed =
        collect_expr_taint_step(scrutinee, tainted, locals, readonly_map, returns, types);
    let scrut_kind = infer_expr_kind(scrutinee, locals, returns, types);
    let scrut_tainted =
        expr_produces_tainted_alias(scrutinee, tainted, locals, readonly_map, returns, types);
    for arm in arms {
        if let celc_parser::Pattern::Variant {
            name,
            binding: Some(b),
        } = &arm.pattern
        {
            if b != "_" {
                let pkind = scrut_kind.payload(name, types);
                changed |= upsert_local_kind(locals, b, pkind.clone());
                if scrut_tainted && pkind.is_owned() && tainted.insert(b.clone()) {
                    changed = true;
                }
            }
        }
        changed |= collect_locals_and_taint_step(
            &arm.body,
            tainted,
            locals,
            readonly_map,
            returns,
            types,
        );
    }
    changed
}

fn collect_expr_taint_step(
    expr: &Expr,
    tainted: &mut HashSet<String>,
    locals: &mut HashMap<String, Kind>,
    readonly_map: &HashMap<String, Vec<bool>>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> bool {
    let mut changed = false;
    match expr {
        Expr::Case { scrutinee, arms } => {
            changed |= collect_match_taint_step(
                scrutinee,
                arms,
                tainted,
                locals,
                readonly_map,
                returns,
                types,
            );
        }
        Expr::Try(t) => {
            changed |= collect_locals_and_taint_step(
                &t.body,
                tainted,
                locals,
                readonly_map,
                returns,
                types,
            );
            if let Some((s, of_e)) = &t.of_matcher {
                let bk = t
                    .body
                    .last()
                    .and_then(|st| match st {
                        Statement::Expr(e) => Some(infer_expr_kind(e, locals, returns, types)),
                        _ => None,
                    })
                    .unwrap_or(Kind::Copy);
                changed |= upsert_local_kind(locals, s, bk.clone());
                let bt = t.body.last().is_some_and(|st| {
                    stmt_tail_produces_tainted_alias(st, tainted, locals, readonly_map, returns, types)
                });
                if bt && bk.is_owned() && tainted.insert(s.clone()) {
                    changed = true;
                }
                changed |=
                    collect_expr_taint_step(of_e, tainted, locals, readonly_map, returns, types);
            }
            if let Some((s, ht, catch_e)) = &t.catch_matcher {
                let ck = if *ht {
                    Kind::Tuple(vec![Kind::Copy, Kind::Copy, Kind::Owned])
                } else {
                    Kind::Copy
                };
                changed |= upsert_local_kind(locals, s, ck);
                changed |= collect_expr_taint_step(
                    catch_e,
                    tainted,
                    locals,
                    readonly_map,
                    returns,
                    types,
                );
            }
            changed |= collect_locals_and_taint_step(
                &t.after_body,
                tainted,
                locals,
                readonly_map,
                returns,
                types,
            );
        }
        Expr::Group(inner) | Expr::Typed { expression: inner, .. } | Expr::Field { base: inner, .. } => {
            changed |=
                collect_expr_taint_step(inner, tainted, locals, readonly_map, returns, types);
        }
        Expr::Unary { operand, .. } => {
            changed |=
                collect_expr_taint_step(operand, tainted, locals, readonly_map, returns, types);
        }
        Expr::Binary {
            operator,
            left,
            right,
        } => {
            changed |= collect_expr_taint_step(left, tainted, locals, readonly_map, returns, types);
            changed |=
                collect_expr_taint_step(right, tainted, locals, readonly_map, returns, types);
            if operator == "=" {
                if let Some(lhs) = Scanner::assigned_local(left) {
                    let rhs_kind = infer_expr_kind(right, locals, returns, types);
                    changed |= upsert_local_kind(locals, lhs, rhs_kind);
                    let kind = locals.get(lhs).cloned().unwrap_or(Kind::Owned);
                    if kind.is_owned()
                        && expr_produces_tainted_alias(
                            right,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        )
                        && tainted.insert(lhs.to_owned())
                    {
                        changed = true;
                    }
                }
            }
        }
        Expr::Call { callee, arguments } => {
            changed |=
                collect_expr_taint_step(callee, tainted, locals, readonly_map, returns, types);
            for a in arguments {
                changed |=
                    collect_expr_taint_step(a, tainted, locals, readonly_map, returns, types);
            }
        }
        Expr::Record { fields, .. } => {
            for (_, v) in fields {
                changed |=
                    collect_expr_taint_step(v, tainted, locals, readonly_map, returns, types);
            }
        }
        Expr::Array(vs) | Expr::BinaryLiteral(vs) => {
            for v in vs {
                changed |=
                    collect_expr_taint_step(v, tainted, locals, readonly_map, returns, types);
            }
        }
        Expr::MapLiteral(entries) => {
            for (k, v) in entries {
                changed |=
                    collect_expr_taint_step(k, tainted, locals, readonly_map, returns, types);
                changed |=
                    collect_expr_taint_step(v, tainted, locals, readonly_map, returns, types);
            }
        }
        Expr::Index { base, index } => {
            changed |= collect_expr_taint_step(base, tainted, locals, readonly_map, returns, types);
            changed |=
                collect_expr_taint_step(index, tainted, locals, readonly_map, returns, types);
        }
        Expr::Slice { base, start, end } => {
            changed |= collect_expr_taint_step(base, tainted, locals, readonly_map, returns, types);
            if let Some(s) = start {
                changed |=
                    collect_expr_taint_step(s, tainted, locals, readonly_map, returns, types);
            }
            if let Some(e) = end {
                changed |=
                    collect_expr_taint_step(e, tainted, locals, readonly_map, returns, types);
            }
        }
        Expr::Comprehension { output, qualifiers } => {
            for q in qualifiers {
                match q {
                    Qualifier::Generate { name, iterable } => {
                        changed |= collect_expr_taint_step(
                            iterable,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        );
                        let elem_kind = match infer_expr_kind(iterable, locals, returns, types) {
                            Kind::Copy => Kind::Copy,
                            Kind::Vector(el) => *el,
                            _ => Kind::Owned,
                        };
                        changed |= upsert_local_kind(locals, name, elem_kind.clone());
                        if name != "_"
                            && elem_kind.is_owned()
                            && expr_produces_tainted_alias(
                                iterable,
                                tainted,
                                locals,
                                readonly_map,
                                returns,
                                types,
                            )
                            && tainted.insert(name.clone())
                        {
                            changed = true;
                        }
                    }
                    Qualifier::MapGenerate {
                        key,
                        value,
                        iterable,
                    } => {
                        changed |= collect_expr_taint_step(
                            iterable,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        );
                        let (k_kind, v_kind) =
                            match infer_expr_kind(iterable, locals, returns, types) {
                                Kind::Map(k, v) => (*k, *v),
                                _ => (Kind::Owned, Kind::Owned),
                            };
                        let iter_tainted = expr_produces_tainted_alias(
                            iterable,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        );
                        changed |= upsert_local_kind(locals, key, k_kind.clone());
                        if key != "_"
                            && k_kind.is_owned()
                            && iter_tainted
                            && tainted.insert(key.clone())
                        {
                            changed = true;
                        }
                        changed |= upsert_local_kind(locals, value, v_kind.clone());
                        if value != "_"
                            && v_kind.is_owned()
                            && iter_tainted
                            && tainted.insert(value.clone())
                        {
                            changed = true;
                        }
                    }
                    Qualifier::BinaryGenerate { name, iterable } => {
                        changed |= collect_expr_taint_step(
                            iterable,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        );
                        changed |= upsert_local_kind(locals, name, Kind::Copy);
                    }
                    Qualifier::Filter(cond) => {
                        changed |= collect_expr_taint_step(
                            cond,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        );
                    }
                }
            }
            match output {
                ComprehensionOutput::List(v) => {
                    changed |=
                        collect_expr_taint_step(v, tainted, locals, readonly_map, returns, types);
                }
                ComprehensionOutput::Map { key, value } => {
                    changed |=
                        collect_expr_taint_step(key, tainted, locals, readonly_map, returns, types);
                    changed |= collect_expr_taint_step(
                        value,
                        tainted,
                        locals,
                        readonly_map,
                        returns,
                        types,
                    );
                }
                ComprehensionOutput::Binary(vs) => {
                    for v in vs {
                        changed |= collect_expr_taint_step(
                            v,
                            tainted,
                            locals,
                            readonly_map,
                            returns,
                            types,
                        );
                    }
                }
            }
        }
        _ => {}
    }
    changed
}

#[allow(clippy::too_many_arguments)]
fn local_is_strictly_readonly_in_scope(
    target: &str,
    initial_locals: &HashMap<String, Kind>,
    body: &[Statement],
    tail: Option<&Statement>,
    tail_returns_value: bool,
    require_read: bool,
    readonly_map: &HashMap<String, Vec<bool>>,
    suspending_fns: &HashSet<String>,
    returns: &HashMap<String, Kind>,
    types: &AggregateTypes,
) -> bool {
    let mut locals = initial_locals.clone();
    let mut tainted: HashSet<String> = HashSet::new();
    tainted.insert(target.to_owned());

    let mut converged = false;
    for _ in 0..64 {
        let mut step = collect_locals_and_taint_step(
            body,
            &mut tainted,
            &mut locals,
            readonly_map,
            returns,
            types,
        );
        if let Some(t) = tail {
            step |= collect_locals_and_taint_step(
                std::slice::from_ref(t),
                &mut tainted,
                &mut locals,
                readonly_map,
                returns,
                types,
            );
        }
        if !step {
            converged = true;
            break;
        }
    }
    if !converged {
        return false;
    }

    let expr_has_await = |root: &Expr| -> bool {
        fn go(expr: &Expr, suspending_fns: &HashSet<String>) -> bool {
            match expr {
                Expr::Unary { operator, operand } => operator == "await" || go(operand, suspending_fns),
                Expr::Typed { expression, .. }
                | Expr::Group(expression)
                | Expr::Field { base: expression, .. } => go(expression, suspending_fns),
                Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
                    go(left, suspending_fns) || go(right, suspending_fns)
                }
                Expr::Slice { base, start, end } => {
                    go(base, suspending_fns)
                        || start.as_deref().is_some_and(|e| go(e, suspending_fns))
                        || end.as_deref().is_some_and(|e| go(e, suspending_fns))
                }
                Expr::Call { callee, arguments } => {
                    callee_qualified_name(callee).is_some_and(|qn| {
                        is_direct_suspending_call(&qn) || suspending_fns.contains(&qn)
                    }) || go(callee, suspending_fns)
                        || arguments.iter().any(|a| go(a, suspending_fns))
                }
                Expr::Record { fields, .. } => fields.iter().any(|(_, v)| go(v, suspending_fns)),
                Expr::Array(items) | Expr::BinaryLiteral(items) => {
                    items.iter().any(|v| go(v, suspending_fns))
                }
                Expr::MapLiteral(entries) => entries
                    .iter()
                    .any(|(k, v)| go(k, suspending_fns) || go(v, suspending_fns)),
                Expr::Case { scrutinee, arms } => {
                    go(scrutinee, suspending_fns)
                        || arms.iter().any(|a| a.body.iter().any(|s| stmt_go(s, suspending_fns)))
                }
                Expr::Try(t) => {
                    t.body.iter().any(|s| stmt_go(s, suspending_fns))
                        || t.of_matcher.as_ref().is_some_and(|(_, e)| go(e, suspending_fns))
                        || t.catch_matcher.as_ref().is_some_and(|(_, _, e)| go(e, suspending_fns))
                        || t.after_body.iter().any(|s| stmt_go(s, suspending_fns))
                }
                Expr::Comprehension { output, qualifiers } => {
                    comprehension_any(output, qualifiers, |e| go(e, suspending_fns))
                }
                _ => false,
            }
        }
        fn stmt_go(stmt: &Statement, suspending_fns: &HashSet<String>) -> bool {
            match stmt {
                Statement::Let { value, .. } | Statement::Expr(value) => go(value, suspending_fns),
                Statement::Return(v) => v.as_ref().is_some_and(|e| go(e, suspending_fns)),
                Statement::Block(b) => b.iter().any(|s| stmt_go(s, suspending_fns)),
                Statement::If { condition, then_body, else_body } => {
                    go(condition, suspending_fns)
                        || then_body.iter().any(|s| stmt_go(s, suspending_fns))
                        || else_body.iter().any(|s| stmt_go(s, suspending_fns))
                }
                Statement::While { condition, body } => {
                    go(condition, suspending_fns) || body.iter().any(|s| stmt_go(s, suspending_fns))
                }
                Statement::For { iterable, body, .. } => {
                    go(iterable, suspending_fns) || body.iter().any(|s| stmt_go(s, suspending_fns))
                }
                Statement::Match { scrutinee, arms } => {
                    go(scrutinee, suspending_fns)
                        || arms.iter().any(|a| a.body.iter().any(|s| stmt_go(s, suspending_fns)))
                }
                Statement::Break | Statement::Continue => false,
            }
        }
        go(root, suspending_fns)
    };

    fn expr_mentions_tainted(expr: &Expr, tainted: &HashSet<String>) -> bool {
        match expr {
            Expr::Variable(name) => tainted.contains(name),
            Expr::Typed { expression, .. }
            | Expr::Group(expression)
            | Expr::Field { base: expression, .. }
            | Expr::Unary { operand: expression, .. } => expr_mentions_tainted(expression, tainted),
            Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
                expr_mentions_tainted(left, tainted) || expr_mentions_tainted(right, tainted)
            }
            Expr::Slice { base, start, end } => {
                expr_mentions_tainted(base, tainted)
                    || start
                        .as_deref()
                        .is_some_and(|e| expr_mentions_tainted(e, tainted))
                    || end
                        .as_deref()
                        .is_some_and(|e| expr_mentions_tainted(e, tainted))
            }
            Expr::Call { callee, arguments } => {
                expr_mentions_tainted(callee, tainted)
                    || arguments.iter().any(|a| expr_mentions_tainted(a, tainted))
            }
            Expr::Record { fields, .. } => {
                fields.iter().any(|(_, v)| expr_mentions_tainted(v, tainted))
            }
            Expr::Array(items) | Expr::BinaryLiteral(items) => {
                items.iter().any(|v| expr_mentions_tainted(v, tainted))
            }
            Expr::MapLiteral(entries) => entries
                .iter()
                .any(|(k, v)| expr_mentions_tainted(k, tainted) || expr_mentions_tainted(v, tainted)),
            Expr::Case { scrutinee, arms } => {
                expr_mentions_tainted(scrutinee, tainted)
                    || arms
                        .iter()
                        .any(|a| a.body.iter().any(|s| stmt_mentions_tainted(s, tainted)))
            }
            Expr::Try(t) => {
                t.body.iter().any(|s| stmt_mentions_tainted(s, tainted))
                    || t.of_matcher
                        .as_ref()
                        .is_some_and(|(_, e)| expr_mentions_tainted(e, tainted))
                    || t.catch_matcher
                        .as_ref()
                        .is_some_and(|(_, _, e)| expr_mentions_tainted(e, tainted))
                    || t.after_body
                        .iter()
                        .any(|s| stmt_mentions_tainted(s, tainted))
            }
            Expr::Comprehension { output, qualifiers } => {
                comprehension_any(output, qualifiers, |e| expr_mentions_tainted(e, tainted))
            }
            Expr::Integer(_)
            | Expr::UnsignedInteger(_)
            | Expr::WideInteger(_)
            | Expr::Char(_)
            | Expr::Float(_)
            | Expr::Boolean(_)
            | Expr::String(_)
            | Expr::Atom(_) => false,
        }
    }

    fn stmt_mentions_tainted(stmt: &Statement, tainted: &HashSet<String>) -> bool {
        match stmt {
            Statement::Let { value, .. } | Statement::Expr(value) => {
                expr_mentions_tainted(value, tainted)
            }
            Statement::Return(value) => value
                .as_ref()
                .is_some_and(|e| expr_mentions_tainted(e, tainted)),
            Statement::Block(body) => body.iter().any(|s| stmt_mentions_tainted(s, tainted)),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                expr_mentions_tainted(condition, tainted)
                    || then_body.iter().any(|s| stmt_mentions_tainted(s, tainted))
                    || else_body.iter().any(|s| stmt_mentions_tainted(s, tainted))
            }
            Statement::While { condition, body } => {
                expr_mentions_tainted(condition, tainted)
                    || body.iter().any(|s| stmt_mentions_tainted(s, tainted))
            }
            Statement::For { iterable, body, .. } => {
                expr_mentions_tainted(iterable, tainted)
                    || body.iter().any(|s| stmt_mentions_tainted(s, tainted))
            }
            Statement::Match { scrutinee, arms } => {
                expr_mentions_tainted(scrutinee, tainted)
                    || arms
                        .iter()
                        .any(|a| a.body.iter().any(|s| stmt_mentions_tainted(s, tainted)))
            }
            Statement::Break | Statement::Continue => false,
        }
    }

    fn stmt_has_suspend(stmt: &Statement, expr_susp: &dyn Fn(&Expr) -> bool) -> bool {
        match stmt {
            Statement::Let { value, .. } | Statement::Expr(value) => expr_susp(value),
            Statement::Return(v) => v.as_ref().is_some_and(expr_susp),
            Statement::Block(b) => b.iter().any(|s| stmt_has_suspend(s, expr_susp)),
            Statement::If { condition, then_body, else_body } => {
                expr_susp(condition)
                    || then_body.iter().any(|s| stmt_has_suspend(s, expr_susp))
                    || else_body.iter().any(|s| stmt_has_suspend(s, expr_susp))
            }
            Statement::While { condition, body } => {
                expr_susp(condition) || body.iter().any(|s| stmt_has_suspend(s, expr_susp))
            }
            Statement::For { iterable, body, .. } => {
                expr_susp(iterable) || body.iter().any(|s| stmt_has_suspend(s, expr_susp))
            }
            Statement::Match { scrutinee, arms } => {
                expr_susp(scrutinee)
                    || arms.iter().any(|a| a.body.iter().any(|s| stmt_has_suspend(s, expr_susp)))
            }
            Statement::Break | Statement::Continue => false,
        }
    }

    fn stmts_cross_await(
        stmts: &[Statement],
        after_mentions: bool,
        tainted: &HashSet<String>,
        expr_has_await: &dyn Fn(&Expr) -> bool,
    ) -> bool {
        let mut suffix_mentions = vec![after_mentions; stmts.len() + 1];
        for k in (0..stmts.len()).rev() {
            suffix_mentions[k] = suffix_mentions[k + 1] || stmt_mentions_tainted(&stmts[k], tainted);
        }
        for (i, s) in stmts.iter().enumerate() {
            let rest_mentions = suffix_mentions[i + 1];
            if stmt_has_suspend(s, expr_has_await) && rest_mentions {
                return true;
            }
            match s {
                Statement::Let { value, .. }
                | Statement::Expr(value)
                | Statement::Return(Some(value)) => {
                    if expr_has_await(value) && (rest_mentions || expr_mentions_tainted(value, tainted)) {
                        return true;
                    }
                }
                Statement::Block(b) => {
                    if stmts_cross_await(b, rest_mentions, tainted, expr_has_await) {
                        return true;
                    }
                }
                Statement::If { condition, then_body, else_body } => {
                    let branches_mention = then_body.iter().any(|bs| stmt_mentions_tainted(bs, tainted))
                        || else_body.iter().any(|bs| stmt_mentions_tainted(bs, tainted));
                    if expr_has_await(condition)
                        && (rest_mentions || branches_mention || expr_mentions_tainted(condition, tainted))
                    {
                        return true;
                    }
                    if stmts_cross_await(then_body, rest_mentions, tainted, expr_has_await)
                        || stmts_cross_await(else_body, rest_mentions, tainted, expr_has_await)
                    {
                        return true;
                    }
                }
                Statement::While { condition, body } => {
                    if (expr_has_await(condition) || body.iter().any(|s| stmt_has_suspend(s, expr_has_await)))
                        && (rest_mentions
                            || expr_mentions_tainted(condition, tainted)
                            || body.iter().any(|bs| stmt_mentions_tainted(bs, tainted)))
                    {
                        return true;
                    }
                }
                Statement::For { iterable, body, .. } => {
                    let body_mentions = body.iter().any(|bs| stmt_mentions_tainted(bs, tainted));
                    if expr_has_await(iterable)
                        && (rest_mentions || body_mentions || expr_mentions_tainted(iterable, tainted))
                    {
                        return true;
                    }
                    if body.iter().any(|s| stmt_has_suspend(s, expr_has_await)) && (rest_mentions || body_mentions) {
                        return true;
                    }
                }
                Statement::Match { scrutinee, arms } => {
                    let arms_mention = arms
                        .iter()
                        .any(|a| a.body.iter().any(|bs| stmt_mentions_tainted(bs, tainted)));
                    if expr_has_await(scrutinee)
                        && (rest_mentions || arms_mention || expr_mentions_tainted(scrutinee, tainted))
                    {
                        return true;
                    }
                    for a in arms {
                        if stmts_cross_await(&a.body, rest_mentions, tainted, expr_has_await) {
                            return true;
                        }
                    }
                }
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
            }
        }
        false
    }

    if !require_read {
        let any_suspend = body.iter().any(|s| stmt_has_suspend(s, &expr_has_await))
            || tail.is_some_and(|t| stmt_has_suspend(t, &expr_has_await));
        if any_suspend {
            let tail_mentions = tail.is_some_and(|t| stmt_mentions_tainted(t, &tainted));
            if stmts_cross_await(body, tail_mentions, &tainted, &expr_has_await)
                || tail.is_some_and(|t| {
                    stmts_cross_await(std::slice::from_ref(t), false, &tainted, &expr_has_await)
                })
            {
                return false;
            }
        }
    }

    struct Verifier<'a> {
        target: &'a str,
        is_param_check: bool,
        tainted: &'a HashSet<String>,
        locals: &'a HashMap<String, Kind>,
        readonly_map: &'a HashMap<String, Vec<bool>>,
        returns: &'a HashMap<String, Kind>,
        types: &'a AggregateTypes,
        read_target: bool,
        violated: bool,
    }

    impl Verifier<'_> {
        fn is_tainted_place(&self, expr: &Expr) -> bool {
            Scanner::borrowed_root(expr).is_some_and(|r| self.tainted.contains(r))
        }

        fn taints_value(&self, expr: &Expr) -> bool {
            expr_produces_tainted_alias(
                expr,
                self.tainted,
                self.locals,
                self.readonly_map,
                self.returns,
                self.types,
            )
        }

        fn check_block(&mut self, stmts: &[Statement], block_tail_escapes: bool) {
            for (idx, s) in stmts.iter().enumerate() {
                if self.violated {
                    return;
                }
                let is_tail = block_tail_escapes && idx + 1 == stmts.len();
                self.check_stmt(s, is_tail);
            }
        }

        fn check_stmt(&mut self, stmt: &Statement, stmt_escapes_to_caller: bool) {
            if self.violated {
                return;
            }
            match stmt {
                Statement::Let { name, value, .. } => {
                    fn is_pattern_let_shape(name: &str, value: &Expr) -> bool {
                        if is_pattern_temp_name(name) {
                            return true;
                        }
                        match value {
                            Expr::Group(inner) | Expr::Typed { expression: inner, .. } => {
                                is_pattern_let_shape(name, inner)
                            }
                            Expr::Call { callee, .. } => {
                                matches!(callee.as_ref(), Expr::Variable(n) if is_pattern_projection_intrinsic(n))
                            }
                            Expr::Field { .. } | Expr::Index { .. } => {
                                Scanner::borrowed_root(value).is_some_and(|r| {
                                    is_pattern_temp_name(r)
                                        || r.starts_with(celc_parser::TUPLE_BINDING_PREFIX)
                                })
                            }
                            _ => false,
                        }
                    }
                    let let_consumes = !self.is_param_check && !is_pattern_let_shape(name, value);
                    self.check_expr(value, let_consumes);
                }
                Statement::Return(Some(e)) => {
                    if self.taints_value(e) {
                        self.violated = true;
                        return;
                    }
                    self.check_expr(e, true);
                }
                Statement::Return(None) | Statement::Break | Statement::Continue => {}
                Statement::Expr(e) => {
                    if stmt_escapes_to_caller && self.taints_value(e) {
                        self.violated = true;
                        return;
                    }
                    self.check_expr(e, stmt_escapes_to_caller);
                }
                Statement::Block(b) => self.check_block(b, stmt_escapes_to_caller),
                Statement::If {
                    condition,
                    then_body,
                    else_body,
                } => {
                    self.check_expr(condition, false);
                    self.check_block(then_body, stmt_escapes_to_caller);
                    self.check_block(else_body, stmt_escapes_to_caller);
                }
                Statement::While { condition, body } => {
                    self.check_expr(condition, false);
                    self.check_block(body, false);
                }
                Statement::For { iterable, body, .. } => {
                    self.check_expr(iterable, false);
                    self.check_block(body, false);
                }
                Statement::Match { scrutinee, arms } => {
                    self.check_match(scrutinee, arms, stmt_escapes_to_caller);
                }
            }
        }

        fn check_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], match_escapes: bool) {
            self.check_expr(scrutinee, false);
            for arm in arms {
                if self.violated {
                    return;
                }
                self.check_block(&arm.body, match_escapes);
            }
        }

        fn check_expr(&mut self, expr: &Expr, escapes_or_consumed: bool) {
            if self.violated {
                return;
            }
            if escapes_or_consumed && self.taints_value(expr) {
                self.violated = true;
                return;
            }
            match expr {
                Expr::Variable(name) => {
                    if name == self.target {
                        self.read_target = true;
                    }
                    if escapes_or_consumed
                        && self.tainted.contains(name)
                        && self
                            .locals
                            .get(name)
                            .is_none_or(|k| k.is_owned())
                    {
                        self.violated = true;
                    }
                }
                Expr::Group(inner) | Expr::Typed { expression: inner, .. } => {
                    self.check_expr(inner, escapes_or_consumed);
                }
                Expr::Field { base, .. } => {
                    let out_owned =
                        infer_expr_kind(expr, self.locals, self.returns, self.types).is_owned();
                    self.check_expr(base, escapes_or_consumed && out_owned);
                }
                Expr::Index { base, index } => {
                    let out_owned =
                        infer_expr_kind(expr, self.locals, self.returns, self.types).is_owned();
                    self.check_expr(base, escapes_or_consumed && out_owned);
                    self.check_expr(index, false);
                }
                Expr::Slice { base, start, end } => {
                    let out_owned =
                        infer_expr_kind(expr, self.locals, self.returns, self.types).is_owned();
                    self.check_expr(base, escapes_or_consumed && out_owned);
                    if let Some(s) = start {
                        self.check_expr(s, false);
                    }
                    if let Some(e) = end {
                        self.check_expr(e, false);
                    }
                }
                Expr::Unary { operator, operand } => {
                    // Prohibition 2: `try` early-returns error variants and consumes payload; `await` suspends.
                    let consumes = matches!(operator.as_str(), "try" | "await");
                    if consumes && (self.taints_value(operand) || self.is_tainted_place(operand)) {
                        self.violated = true;
                        return;
                    }
                    self.check_expr(operand, consumes);
                }
                Expr::Binary {
                    operator,
                    left,
                    right,
                } => {
                    if matches!(operator.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=") {
                        // Prohibition 1: mutating a tainted variable's field/index (`p.f = v`, `p[i] = v`),
                        // compound-mutating a tainted variable (`p += v`), or reassigning a `borrowed_view`
                        // binding directly. Plain SSA variable rebinding (`__cel_tco_p0 = next` in TCO loops
                        // or `cur = next`) never mutates the underlying Arena buffer, while monotonic `tainted`
                        // tracking still catches any 0-iteration or conditional escape.
                        let plain_local = if operator == "=" {
                            Scanner::assigned_local(left)
                        } else {
                            None
                        };
                        let blocks_rebind = match plain_local {
                            None => self.is_tainted_place(left),
                            Some(lhs) => !self.is_param_check && lhs == self.target,
                        };
                        if blocks_rebind {
                            self.violated = true;
                            return;
                        }
                        if plain_local.is_none() {
                            self.check_expr(left, false);
                        }
                        let rhs_escapes = plain_local.is_none() || !self.is_param_check;
                        self.check_expr(right, rhs_escapes);
                    } else {
                        self.check_expr(left, false);
                        self.check_expr(right, false);
                    }
                }
                Expr::Call { callee, arguments } => {
                    if let Expr::Variable(name) = callee.as_ref() {
                        // Prohibition 1: in-place collection mutation on a tainted receiver.
                        if is_mutating_collection_builtin(name) {
                            if arguments.first().is_some_and(|a| self.is_tainted_place(a)) {
                                self.violated = true;
                                return;
                            }
                            if let Some(first) = arguments.first() {
                                self.check_expr(first, false);
                            }
                            for (idx, arg) in arguments.iter().enumerate().skip(1) {
                                let ro = matches!(
                                    name.as_str(),
                                    "vec_extend"
                                        | "map_put"
                                        | "map_remove"
                                        | "binary_extend"
                                        | "str_push"
                                ) && idx == 1
                                    || name == "str_insert" && idx == 2
                                    || name == "str_replace_range" && idx == 3;
                                self.check_expr(arg, !ro);
                            }
                            return;
                        }
                        // Prohibition 3: enum variant constructors (`Some(t)`, `Ok(t)`, nominal variants)
                        // and Actor/process send/spawn boundaries consume & escape their payloads.
                        if self.types.constructor(name).is_some()
                            || matches!(name.as_str(), "Some" | "Ok" | "Err" | "send" | "spawn")
                            || name == "__cel_proc_send_op"
                            || name.starts_with("__cel_proc_spawn")
                        {
                            for a in arguments {
                                self.check_expr(a, true);
                            }
                            return;
                        }
                    }
                    // Indirect function-pointer call on non-Variable callee fails closed.
                    let qname = callee_qualified_name(callee);
                    if qname.is_none() {
                        self.check_expr(callee, true);
                        for a in arguments {
                            self.check_expr(a, true);
                        }
                        return;
                    }
                    let qn = qname.unwrap();
                    let fn_ro = self.readonly_map.get(&qn);
                    for (arg_idx, arg) in arguments.iter().enumerate() {
                        let slot_ro = is_readonly_builtin_arg(&qn, arg_idx)
                            || fn_ro
                                .and_then(|flags| flags.get(arg_idx).copied())
                                .unwrap_or(false);
                        let prop_escape =
                            !slot_ro || (escapes_or_consumed && is_pattern_projection_intrinsic(&qn));
                        self.check_expr(arg, prop_escape);
                    }
                }
                // Prohibition 3: Record/Tuple constructors, Array/Binary/Map literals, Comprehensions.
                Expr::Record { fields, .. } => {
                    for (_, v) in fields {
                        self.check_expr(v, true);
                    }
                }
                Expr::Array(vs) | Expr::BinaryLiteral(vs) => {
                    for v in vs {
                        self.check_expr(v, true);
                    }
                }
                Expr::MapLiteral(entries) => {
                    for (k, v) in entries {
                        self.check_expr(k, false);
                        self.check_expr(v, true);
                    }
                }
                Expr::Case { scrutinee, arms } => {
                    self.check_match(scrutinee, arms, escapes_or_consumed);
                }
                Expr::Try(t) => {
                    self.check_block(&t.body, t.of_matcher.is_none() && escapes_or_consumed);
                    if let Some((_, of_e)) = &t.of_matcher {
                        self.check_expr(of_e, escapes_or_consumed);
                    }
                    if let Some((_, _, catch_e)) = &t.catch_matcher {
                        self.check_expr(catch_e, escapes_or_consumed);
                    }
                    self.check_block(&t.after_body, false);
                }
                Expr::Comprehension { output, qualifiers } => {
                    for q in qualifiers {
                        match q {
                            Qualifier::Generate { iterable, .. }
                            | Qualifier::MapGenerate { iterable, .. }
                            | Qualifier::BinaryGenerate { iterable, .. } => {
                                self.check_expr(iterable, false);
                            }
                            Qualifier::Filter(cond) => self.check_expr(cond, false),
                        }
                    }
                    match output {
                        ComprehensionOutput::List(v) => self.check_expr(v, true),
                        ComprehensionOutput::Map { key, value } => {
                            self.check_expr(key, false);
                            self.check_expr(value, true);
                        }
                        ComprehensionOutput::Binary(vs) => {
                            for v in vs {
                                self.check_expr(v, true);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut verifier = Verifier {
        target,
        is_param_check: require_read,
        tainted: &tainted,
        locals: &locals,
        readonly_map,
        returns,
        types,
        read_target: false,
        violated: false,
    };
    if let Some(t) = tail {
        verifier.check_block(body, false);
        verifier.check_stmt(t, tail_returns_value);
    } else {
        verifier.check_block(body, tail_returns_value);
    }
    (!require_read || verifier.read_target) && !verifier.violated
}

fn is_direct_suspending_call(name: &str) -> bool {
    let is_async_proc_op = celc_parser::proc_syntax::is_proc_intrinsic(name)
        && !name.starts_with("__cel_proc_void_entry_")
        && !matches!(
            name,
            celc_parser::proc_syntax::PROC_PID_TO_U64
                | celc_parser::proc_syntax::PROC_U64_TO_PID
                | celc_parser::proc_syntax::PROC_TREF_TO_U64
                | celc_parser::proc_syntax::PROC_U64_TO_TREF
                | celc_parser::proc_syntax::PROC_MARK_REF
                | celc_parser::proc_syntax::PROC_TIMEOUT_MS
                | celc_parser::proc_syntax::PROC_GS_BIND_FROM
        );
    is_async_proc_op
        || matches!(name, celc_parser::runtime_primitives::SLEEP_MS | "receive")
        || name.starts_with("__cel_owned_async_")
        || celc_parser::runtime_primitives::is_local_actor(name)
        || celc_parser::runtime_primitives::actor_operation(name).is_some()
        || (celc_parser::runtime_primitives::is_builtin(name)
            && !celc_parser::runtime_primitives::is_non_blocking_primitive(name))
}

fn collect_direct_callees(stmts: &[Statement], out: &mut HashSet<String>) {
    fn walk_expr(e: &Expr, out: &mut HashSet<String>) {
        match e {
            Expr::Call { callee, arguments } => {
                if let Some(qn) = callee_qualified_name(callee) {
                    out.insert(qn);
                } else {
                    walk_expr(callee, out);
                }
                for a in arguments {
                    walk_expr(a, out);
                }
            }
            Expr::Case { scrutinee, arms } => {
                walk_expr(scrutinee, out);
                for arm in arms {
                    collect_direct_callees(&arm.body, out);
                }
            }
            Expr::Try(t) => {
                collect_direct_callees(&t.body, out);
                if let Some((_, e)) = &t.of_matcher {
                    walk_expr(e, out);
                }
                if let Some((_, _, e)) = &t.catch_matcher {
                    walk_expr(e, out);
                }
                collect_direct_callees(&t.after_body, out);
            }
            Expr::Group(i) | Expr::Typed { expression: i, .. } | Expr::Field { base: i, .. } | Expr::Unary { operand: i, .. } => {
                walk_expr(i, out);
            }
            Expr::Binary { left, right, .. } | Expr::Index { base: left, index: right } => {
                walk_expr(left, out);
                walk_expr(right, out);
            }
            Expr::Slice { base, start, end } => {
                walk_expr(base, out);
                if let Some(s) = start {
                    walk_expr(s, out);
                }
                if let Some(e) = end {
                    walk_expr(e, out);
                }
            }
            Expr::Record { fields, .. } => {
                for (_, v) in fields {
                    walk_expr(v, out);
                }
            }
            Expr::Array(vs) | Expr::BinaryLiteral(vs) => {
                for v in vs {
                    walk_expr(v, out);
                }
            }
            Expr::MapLiteral(entries) => {
                for (k, v) in entries {
                    walk_expr(k, out);
                    walk_expr(v, out);
                }
            }
            Expr::Comprehension { output, qualifiers } => {
                let _ = comprehension_any(output, qualifiers, |v| {
                    walk_expr(v, out);
                    false
                });
            }
            _ => {}
        }
    }
    for s in stmts {
        match s {
            Statement::Let { value: e, .. }
            | Statement::Return(Some(e))
            | Statement::Expr(e) => walk_expr(e, out),
            Statement::Return(None) | Statement::Break | Statement::Continue => {}
            Statement::Block(b) => collect_direct_callees(b, out),
            Statement::If {
                condition,
                then_body,
                else_body,
            } => {
                walk_expr(condition, out);
                collect_direct_callees(then_body, out);
                collect_direct_callees(else_body, out);
            }
            Statement::While { condition, body } => {
                walk_expr(condition, out);
                collect_direct_callees(body, out);
            }
            Statement::For { iterable, body, .. } => {
                walk_expr(iterable, out);
                collect_direct_callees(body, out);
            }
            Statement::Match { scrutinee, arms } => {
                walk_expr(scrutinee, out);
                for arm in arms {
                    collect_direct_callees(&arm.body, out);
                }
            }
        }
    }
}

type ProgramFacts = (
    HashMap<String, Kind>,
    HashMap<String, Vec<bool>>,
    HashSet<String>,
);

fn infer_program_facts(program: &Program, types: &AggregateTypes) -> ProgramFacts {
    let mut returns = HashMap::new();
    let mut fn_items: Vec<&Function> = Vec::new();
    let mut callees_map: HashMap<String, HashSet<String>> = HashMap::new();
    let mut suspending: HashSet<String> = HashSet::new();

    for item in &program.items {
        if let Item::Function(function) = item {
            let ret_kind = function
                .output
                .as_ref()
                .map(|ty| Scanner::ty(ty, types))
                .unwrap_or(Kind::Copy);
            returns.insert(function.name.clone(), ret_kind);
            let mut direct_callees = HashSet::new();
            collect_direct_callees(&function.body, &mut direct_callees);
            let has_await = celc_parser::block_has_expression(&function.body, &|e| {
                matches!(e, Expr::Unary { operator, .. } if operator == "await")
            });
            if function.is_async
                || has_await
                || direct_callees.iter().any(|c| is_direct_suspending_call(c))
            {
                suspending.insert(function.name.clone());
            }
            callees_map.insert(function.name.clone(), direct_callees);
            fn_items.push(function);
        }
    }

    // Transitive suspension closure: any helper calling a suspending function cannot hold
    // implicit read-only borrows across the transitive suspension point.
    loop {
        let mut added = false;
        for f in &fn_items {
            if suspending.contains(&f.name) {
                continue;
            }
            if callees_map
                .get(&f.name)
                .is_some_and(|cs| cs.iter().any(|c| suspending.contains(c)))
            {
                suspending.insert(f.name.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    // Greatest Fixed-Point initialization: all Owned parameters of non-suspending functions
    // start at `true` (`Copy` parameters are `false` because they are trivially copied by value
    // and never own a heap Arena handle).
    let mut readonly_map: HashMap<String, Vec<bool>> = HashMap::with_capacity(fn_items.len());
    let mut param_locals_map: HashMap<String, HashMap<String, Kind>> =
        HashMap::with_capacity(fn_items.len());

    for f in &fn_items {
        let mut locals = HashMap::with_capacity(f.params.len());
        for p in &f.params {
            locals.insert(p.name.clone(), Scanner::ty(&p.ty, types));
        }
        if suspending.contains(&f.name) {
            readonly_map.insert(f.name.clone(), vec![false; f.params.len()]);
        } else {
            let flags = f
                .params
                .iter()
                .map(|p| locals.get(&p.name).is_some_and(Kind::is_owned))
                .collect();
            readonly_map.insert(f.name.clone(), flags);
        }
        param_locals_map.insert(f.name.clone(), locals);
    }

    // Monotone contraction until Greatest Fixed-Point is reached.
    // On rounds > 0, only re-evaluate functions that directly call a callee whose
    // `readonly_map` flags contracted in the previous round.
    let mut dirty_callees: Option<HashSet<String>> = None;
    loop {
        let mut next_dirty = HashSet::new();
        for f in &fn_items {
            if let Some(ref prev_dirty) = dirty_callees {
                let calls_dirty = callees_map
                    .get(&f.name)
                    .is_some_and(|cs| cs.iter().any(|c| prev_dirty.contains(c)));
                if !calls_dirty {
                    continue;
                }
            }
            let current_flags = readonly_map[&f.name].clone();
            if !current_flags.iter().any(|&b| b) {
                continue;
            }
            let initial_locals = &param_locals_map[&f.name];
            let tail_returns_value = f
                .output
                .as_ref()
                .is_some_and(|ty| ty.name != "void" && ty.name != "()");
            let mut next_flags = current_flags.clone();
            for (idx, param) in f.params.iter().enumerate() {
                if !next_flags[idx] {
                    continue;
                }
                if !local_is_strictly_readonly_in_scope(
                    &param.name,
                    initial_locals,
                    &f.body,
                    None,
                    tail_returns_value,
                    true,
                    &readonly_map,
                    &suspending,
                    &returns,
                    types,
                ) {
                    next_flags[idx] = false;
                }
            }
            if next_flags != current_flags {
                readonly_map.insert(f.name.clone(), next_flags);
                next_dirty.insert(f.name.clone());
            }
        }
        if next_dirty.is_empty() {
            break;
        }
        dirty_callees = Some(next_dirty);
    }

    (returns, readonly_map, suspending)
}

/// Compute the exact per-parameter read-only borrow bitmask for every function in `program`.
/// For each function name, bit `i` is `true` iff parameter `i` is an `Owned` type that is
/// proven non-suspending, non-mutated, and non-escaping across the whole call graph.
pub fn infer_readonly_params(program: &Program) -> HashMap<String, Vec<bool>> {
    let (types, _) = AggregateTypes::build(program);
    infer_program_facts(program, &types).1
}

fn scan_fn(
    f: &Function,
    returns: &Arc<HashMap<String, Kind>>,
    readonly_params: &Arc<HashMap<String, Vec<bool>>>,
    suspending_fns: &Arc<HashSet<String>>,
    types: &Arc<AggregateTypes>,
) -> Vec<Diagnostic> {
    let mut scanner = Scanner::with_returns(returns, readonly_params, suspending_fns, types);
    scanner.parameters(&f.params);
    let has_value_output = f
        .output
        .as_ref()
        .is_some_and(|ty| ty.name != "void" && ty.name != "()");
    if has_value_output {
        if let Some((last @ Statement::Expr(tail_expr), prefix)) = f.body.split_last() {
            if scanner.statements_with_tail(prefix, Some(last), true) {
                let kind = scanner.expr(tail_expr, true);
                if kind == Kind::Borrow || scanner.contains_borrow(tail_expr) {
                    scanner.diagnose(
                        "EscapingBorrow",
                        "cannot return an Actor-local borrowed reference",
                    );
                }
            }
            return scanner.errors;
        }
    }
    scanner.statements(&f.body);
    scanner.errors
}

fn scan_actor(
    actor: &Actor,
    global: &Arc<HashMap<String, Kind>>,
    readonly_params: &Arc<HashMap<String, Vec<bool>>>,
    suspending_fns: &Arc<HashSet<String>>,
    types: &Arc<AggregateTypes>,
) -> Vec<Diagnostic> {
    let mut outputs = global.as_ref().clone();
    for handler in &actor.handlers {
        outputs.insert(
            handler.name.clone(),
            handler
                .output
                .as_ref()
                .map(|ty| Scanner::ty(ty, types))
                .unwrap_or(Kind::Copy),
        );
    }
    let returns = Arc::new(outputs);
    let mut result = Vec::new();
    for handler in &actor.handlers {
        result.extend(scan_fn(handler, &returns, readonly_params, suspending_fns, types));
    }
    for upgrade in &actor.upgrades {
        let mut scanner = Scanner::with_returns(&returns, readonly_params, suspending_fns, types);
        scanner
            .bindings
            .insert(upgrade.old_parameter.clone(), Binding::owned_or_copy(Kind::Owned));
        scanner.statements(&upgrade.body);
        result.extend(scanner.errors);
    }
    result
}

pub fn check(program: &Program) -> Vec<Diagnostic> {
    let normalized = celc_parser::local_infer::normalize_program(program);
    let program = normalized.as_ref().unwrap_or(program);
    let (types, type_errors) = AggregateTypes::build(program);
    let types = Arc::new(types);
    let (returns, readonly_params, suspending_fns) = infer_program_facts(program, &types);
    let returns = Arc::new(returns);
    let readonly_params = Arc::new(readonly_params);
    let suspending_fns = Arc::new(suspending_fns);
    let mut result = type_errors
        .into_iter()
        .map(|error| Diagnostic {
            code: error.code,
            message: error.message,
        })
        .collect::<Vec<_>>();
    for item in &program.items {
        match item {
            Item::Function(function) => result.extend(scan_fn(
                function,
                &returns,
                &readonly_params,
                &suspending_fns,
                &types,
            )),
            Item::Actor(actor) => result.extend(scan_actor(
                actor,
                &returns,
                &readonly_params,
                &suspending_fns,
                &types,
            )),
        }
    }
    result
}

#[cfg(test)]
mod tests{
 use super::*;
 use celc_parser::parse;
 #[test]
 fn string_intrinsics_and_comparisons_read_without_moving_the_source(){
  let source=r#"
   f():String ->
    text:String="你好",
    print(text),print(text),
    n=len(text),a=n,b=n,
    n2=str_len(text),c=n2,d=n2,
    equal=str_eq(text,text),e=equal,f=equal,
    compare=text==text,compare2=text!=text,
    joined=str_concat(text,text),
    sliced=str_slice(text,0,3),
    ranged=text[..3],
    print(text),print(joined),print(joined),print(sliced),print(ranged),
    return ranged
   .
  "#;
  let program=parse(source).unwrap();
  assert!(celc_hir::check(&program).is_empty());
  let errors=check(&program);
  assert!(errors.is_empty(),"{errors:?}");
 }
 #[test]
 fn readonly_string_uses_still_reject_previously_moved_values(){
  for use_site in ["print(text)","len(text)","str_len(text)","str_eq(text,\"x\")",
   "str_concat(text,\"x\")","str_slice(text,0,1)","text[..]","text==\"x\"","text!=\"x\""]{
   let source=format!("f() -> text:String=\"x\",moved=text,{use_site}.");
   let errors=check(&parse(&source).unwrap());
   assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{source}: {errors:?}");
  }
 }
 #[test]
 fn string_concat_and_slice_results_are_owned_and_normal_calls_consume_them(){
  for expression in ["str_concat(text,\"x\")","str_slice(text,0,1)","text[..1]"]{
   let source=format!("f() -> text:String=\"x\",value={expression},first=value,second=value.");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="UseAfterMove"),"{source}");
  }
  let program=parse(r#"consume(value:String) -> {}. f() -> text:String="x",consume(text),print(text)."#).unwrap();
  assert!(check(&program).iter().any(|e|e.code=="UseAfterMove"));
 }
 #[test]
 fn arrays_and_snapshot_slices_are_copy_and_indexed_updates_scan_all_children(){
  let source=r#"
   struct P{x:i64}
   f() ->
    values=[P{x:1},P{x:2}],
    first=values,second=values,
    snapshot=values[..],
    a=snapshot,b=snapshot,
    snapshot[0].x+=1,values[1].x=3,
    item=snapshot[0],c=item,d=item,
    count=len(snapshot),e=count,f=count
   .
  "#;
  let program=parse(source).unwrap();
  assert!(celc_hir::check(&program).is_empty());
  let errors=check(&program);
  assert!(errors.is_empty(),"{errors:?}");
  for use_site in ["invalid=[text]","invalid=values[consume(text)]",
   "invalid=values[consume(text)..]","values[consume(text)]=1"]{
   let source=format!("consume(value:String):i64 -> return 0. f() -> values=[1,2],text:String=\"x\",{use_site},print(text).");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn new_expression_children_keep_borrow_and_actor_state_provenance(){
  for operand in ["write([&text])","write(values[read(&text)])", "write(values[read(&text)..])"]{
   let source=format!("async f() -> values=[1,2],text:String=\"x\",await {operand}.");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="BorrowIntoAwait"),"{source}");
  }
  let actor=parse("async f() -> await write([state.count]).").unwrap();
  assert!(check(&actor).iter().any(|e|e.code=="ActorStateAcrossSuspend"));
  let borrowed=parse("f() -> values=[1,2],reference=&values[0],values[0]=3.").unwrap();
  assert!(check(&borrowed).iter().any(|e|e.code=="AssignWhileBorrowed"));
 }
 #[test]
 fn validated_inline_aggregates_copy_through_fields_calls_sums_and_patterns(){
  let source=r#"
   struct Point{x:i64,enabled:bool}
   struct Packet{point:Point,value:Option<Result<u64,bool>>}
   enum Choice{Empty,Value(Packet)}
   identity(value:Choice):Choice -> return value.
   run() ->
    point=Point{x:1,enabled:true},
    other=point,
    again=point,
    n=point.x,
    n2=n,
    n3=n,
    packet=Packet{point:point,value:Some(Ok(7))},
    copy=packet,
    again_packet=packet,
    selected=identity(Choice::Value(packet)),
    selected_copy=selected,
    selected_again=selected,
    case selected of
     Choice::Empty -> begin end;
     Choice::Value(value) -> begin
      local=value,
      first=local,
      second=local
     end
    end
   .
  "#;
  let program=parse(source).unwrap();
  assert!(celc_hir::check(&program).is_empty());
  let errors=check(&program);
  assert!(errors.is_empty(),"{errors:?}");
 }
 #[test]
 fn owned_aggregate_definitions_never_grant_copy_to_owned_values(){
  let program=parse(r#"
   struct Bad{text:String}
   f(value:Bad) -> first=value,second=value.
  "#).unwrap();
  let errors=check(&program);
  assert!(celc_hir::check(&program).is_empty());
  assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{errors:?}");
  for declaration in ["struct Bad{x:Missing}","struct Bad{x:Bad}",
    "enum Bad{Owned(Option<String>)}"]{
   let source=format!("{declaration} f(value:Bad) -> first=value,second=value.");
   assert!(check(&parse(&source).unwrap()).iter().any(|e|e.code=="UseAfterMove"));
  }
 }
 #[test]
 fn record_scanning_consumes_all_owned_initializers_and_keeps_string_move_rules(){
  for source in [
   r#"struct Bad{first:String,second:String} f() -> text:String="x",bad=Bad{first:text,second:text}."#,
   r#"struct Good{value:i64} f() -> text:String="x",bad=Good{unknown:text},again=text."#,
   r#"struct Good{value:i64} f() -> good=Good{value:1},text:String="x",first=text,second=text."#,
  ]{
   let errors=check(&parse(source).unwrap());
   assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{source}: {errors:?}");
  }
 }
 #[test]
 fn enum_pattern_copy_bindings_do_not_escape_their_arm(){
  let program=parse(r#"
   enum Choice{Empty,Value(i64)}
   f(c:Choice) ->
    case c of Choice::Value(n) -> begin a=n,b=a,d=a end; Choice::Empty -> begin end end,
    text:String="x",
    n=text,
    moved=n,
    again=n
   .
  "#).unwrap();
  let errors=check(&program);
  assert!(!errors.iter().any(|e|e.code=="DuplicateBinding"),"{errors:?}");
  assert!(errors.iter().any(|e|e.code=="UseAfterMove"),"{errors:?}");
 }
 #[test]
 fn nested_ownership_analysis_budget_fails_closed(){
  let ast=parse(r#"
   main() ->
    value:String="hello",
    n:i64=0,
    while n<2{
     while n<3{
      consume(value),
      n+=1
     },
     n+=1
    }
   .
  "#).unwrap();
  let Item::Function(function)=&ast.items[0] else{panic!("fn")};
  let mut scanner=Scanner::new();
  scanner.fuel=3;
  scanner.statements(&function.body);
  assert!(scanner.errors.iter().any(|d|
   d.code=="OwnershipAnalysisLimit"));
 }
 #[test]
 fn borrowing_temporaries_and_unmanaged_state_is_rejected(){
  for source in [
   r#"main() -> r=&("temporary")."#,
   r#"main() -> r=&(1+2)."#,
   r#"main() -> r=&create()."#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="BorrowTemporary"),
    "borrow of temporary needs a stable owned root: {diagnostics:?}");
  }
  let ast=parse(r#"main() -> r=&state.value."#).unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="BorrowActorState"));
 }
 #[test]
 fn borrowing_a_live_local_is_allowed_before_it_expires(){
  let ast=parse(r#"main() -> s:String="abc",r=&s,consume(r)."#)
   .unwrap();
  assert!(!check(&ast).iter().any(|d|
   matches!(d.code,"BorrowTemporary"|"BorrowUnknownRoot"|"BorrowActorState")));
 }
 #[test]
 fn known_scalar_and_copy_sum_function_results_remain_copy(){
  let ast=parse(r#"
   scalar():i64 -> return 7.
   flag():bool -> return true.
   opt():Option<i64> -> return Some(7).
   main() ->
    n=scalar(),
    a=n,
    b=n,
    ok=flag(),
    first=ok,
    second=ok,
    result=opt(),
    copy=result,
    again=result
   .
  "#).unwrap();
  assert!(!check(&ast).iter().any(|d|d.code=="UseAfterMove"));
 }
 #[test]
 fn known_owned_function_results_remain_move_only(){
  let ast=parse(r#"
   text():String -> return "owned".
   possible():Option<String> -> return Some("owned").
   main() ->
    a=text(),
    taken=a,
    again=a,
    b=possible(),
    first=b,
    second=b
   .
  "#).unwrap();
  assert!(check(&ast).iter().filter(|d|d.code=="UseAfterMove").count()>=2);
 }
 #[test]
 fn shallow_option_and_result_are_copy_only_for_copy_payloads(){
  let copy=parse(r#"
   main(a:Option<i64>,b:Result<bool,i64>) ->
    one=a,
    two=a,
    yes=b,
    no=b
   .
  "#).unwrap();
  assert!(!check(&copy).iter().any(|d|d.code=="UseAfterMove"));
  let owned=parse(r#"
   main(a:Option<String>,b:Result<i64,String>) ->
    one=a,
    two=a,
    yes=b,
    no=b
   .
  "#).unwrap();
  assert!(check(&owned).iter().filter(|d|d.code=="UseAfterMove").count()>=2);
 }
 #[test]
 fn borrower_cannot_escape_a_shorter_lexical_owner_scope(){
  for source in [
   r#"main() -> source:String="outer",r=&source,
      {temporary:String="short",r=&temporary},
      consume(r)."#,
   r#"main() -> source:String="outer",r=&source,
      while true{temporary:String="short",r=&temporary,break},
      consume(r)."#,
   r#"main() -> source:String="outer",r=&source,i:i64=0,
      while i<3{temporary:String="short",r=&temporary,i+=1,continue},
      consume(r)."#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="EscapingLocalBorrow"),
    "dangling local reference must be rejected: {diagnostics:?}");
  }
 }
 #[test]
 fn reference_to_a_long_lived_owner_can_cross_an_inner_scope(){
  let src=r#"
   main() ->
    source:String="stable",
    r=&source,
    {
     temporary:String="short",
     r=&source
    },
    consume(r)
   .
  "#;
  assert!(!check(&parse(src).unwrap()).iter().any(|d|
   d.code=="EscapingLocalBorrow"));
 }
 #[test]
 fn a_value_consumed_in_one_iteration_is_unavailable_in_the_next(){
  for source in [
   r#"main() -> value:String="hello",i:i64=0,
      while i<4{consume(value),i+=1}."#,
   r#"main() -> value:String="hello",i:i64=0,
      while i<4{consume(value),i+=1,continue}."#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="UseAfterMove"),
    "loop backedge must carry the moved state: {diagnostics:?}");
  }
 }
 #[test]
 fn reinitialization_before_each_iteration_use_is_not_a_move_error(){
  let source=r#"
   main() ->
    value:String="start",
    i:i64=0,
    while i<4{
     value="new",
     consume(value),
     i+=1
    }
   .
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="UseAfterMove"));
 }
 #[test]
 fn branches_that_all_reinitialize_allow_a_new_owned_value(){
  for source in [
   r#"main(flag:bool) -> value:String="old",consume(value),
      if flag -> begin value="yes" end; _ -> begin value="no" end end,
      consume(value)."#,
   r#"main(flag:bool) -> value:String="old",consume(value),
      case flag of true -> begin value="yes" end; false -> begin value="no" end end,
      consume(value)."#,
   r#"main() -> value:String="old",consume(value),
      {value="new"},consume(value)."#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(!diagnostics.iter().any(|d|d.code=="UseAfterMove"),
    "all live paths reinitialize their owned value: {diagnostics:?}");
  }
 }
 #[test]
 fn loop_borrow_sources_remain_visible_after_break(){
  let source=r#"
   main(flag:bool) ->
    one:String="first",
    two:String="second",
    r=&one,
    while flag{
     r=&two,
     break
    },
    moved=two
   .
  "#;
  assert!(check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"));
 }
 #[test]
 fn constant_short_circuit_does_not_move_unreachable_rhs_inputs(){
  for literal in ["false andalso consume(value)","true orelse consume(value)"]{
   let src=format!(
    "main() -> value:String=\"hello\",ready:bool={literal},consume(value).");
   let ast=parse(&src).unwrap();
   assert!(!check(&ast).iter().any(|d|d.code=="UseAfterMove"),
    "RHS is unreachable: {literal}");
  }
  for literal in ["true andalso consume(value)","false orelse consume(value)"]{
   let src=format!(
    "main() -> value:String=\"hello\",ready:bool={literal},consume(value).");
   let ast=parse(&src).unwrap();
   assert!(check(&ast).iter().any(|d|d.code=="UseAfterMove"),
    "RHS is reachable: {literal}");
  }
 }
 #[test]
 fn optional_short_circuit_reinitialization_does_not_clear_a_move(){
  for expression in [
   "flag andalso ((value=\"new\")==\"new\")",
   "flag orelse ((value=\"new\")==\"new\")",
   "flag andalso (true andalso ((value=\"new\")==\"new\"))",
  ]{
   let source=format!("main(flag:bool) -> value:String=\"old\",
    consume(value),ready={expression},consume(value).");
   let diagnostics=check(&parse(&source).unwrap());
   assert!(diagnostics.iter().any(|d|d.code=="UseAfterMove"),
    "skipped RHS cannot reinitialize value: {expression}: {diagnostics:?}");
  }
 }
 #[test]
 fn optional_short_circuit_borrow_rebinding_preserves_both_roots(){
  for operator in ["andalso","orelse"]{
   for root in ["left","right"]{
    let source=format!("main(flag:bool) -> left:String=\"left\",right:String=\"right\",r=&left,ready=flag {operator} ((r=&right)==r),consume({root}).");
    let diagnostics=check(&parse(&source).unwrap());
    assert!(diagnostics.iter().any(|d|d.code=="MoveWhileBorrowed"),
     "either RHS path may retain {root}: {diagnostics:?}");
   }
  }
 }
 #[test]
 fn mandatory_short_circuit_rhs_can_reinitialize_moved_values(){
  for expression in [
   "true andalso ((value=\"new\")==\"new\")",
   "false orelse ((value=\"new\")==\"new\")",
  ]{
   let source=format!("main() -> value:String=\"old\",
    consume(value),ready={expression},consume(value).");
   let diagnostics=check(&parse(&source).unwrap());
   assert!(diagnostics.is_empty(),"{expression}: {diagnostics:?}");
  }
 }
 #[test]
 fn short_circuit_join_starts_after_unconditional_lhs_effects(){
  let source=r#"main(flag:bool) -> value:String="old",consume(value),
   ready=((value="new")=="new") andalso flag,consume(value)."#;
  let diagnostics=check(&parse(source).unwrap());
  assert!(diagnostics.is_empty(),"{diagnostics:?}");
 }
 #[test]
 fn optional_short_circuit_rhs_moves_still_reach_following_statements(){
  for operator in ["andalso","orelse"]{
   let source=format!("main(flag:bool) -> value:String=\"old\",ready=flag {operator} consume(value),consume(value).");
   assert!(check(&parse(&source).unwrap()).iter().any(|d|d.code=="UseAfterMove"));
  }
 }
 #[test]
 fn mandatory_short_circuit_borrow_rebinding_releases_previous_root(){
  for expression in ["true andalso ((r=&right)==r)","false orelse ((r=&right)==r)"]{
   let source=format!("main() -> left:String=\"left\",
    right:String=\"right\",r=&left,ready={expression},consume(left).");
   let diagnostics=check(&parse(&source).unwrap());
   assert!(diagnostics.is_empty(),"{expression}: {diagnostics:?}");
  }
 }
 #[test]
 fn scalar_binary_expressions_remain_copy_values(){
  let ast=parse(r#"main() -> total=1+2,consume(total),consume(total)."#)
   .unwrap();
  assert!(!check(&ast).iter().any(|d|d.code=="UseAfterMove"));
 }
 #[test]
 fn cannot_move_or_replace_local_while_a_live_reference_borrows_it(){
  for source in [
   r#"main() -> value:String="hello",r=&value,taken=value."#,
   r#"main() -> value:String="hello",r=&value,value="other"."#,
   r#"main() -> value:String="hello",r=&value,value+="other"."#,
  ]{
   let diagnostics=check(&parse(source).unwrap());
   assert!(diagnostics.iter().any(|d|matches!(d.code,
    "MoveWhileBorrowed"|"AssignWhileBorrowed")),
    "{diagnostics:?}");
  }
 }
 #[test]
 fn transitive_borrow_aliases_keep_the_original_root_live(){
  let source=r#"
   main() ->
    value:String="hello",
    first=&value,
    second=first,
    taken=value
   .
  "#;
  assert!(check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"));
 }
 #[test]
 fn finished_inner_borrow_scope_no_longer_blocks_owner_move(){
  let source=r#"
   main() ->
    value:String="hello",
    {r=&value},
    taken=value
   .
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"));
 }
 #[test]
 fn conditional_borrow_sources_are_conservatively_unioned(){
  let source=r#"
   main(flag:bool) ->
    left:String="left",
    right:String="right",
    borrowed=&left,
    if flag -> begin borrowed=&right end end,
    taken=right
   .
  "#;
  assert!(check(&parse(source).unwrap()).iter().any(|d|
   d.code=="MoveWhileBorrowed"),
   "a possible borrowed root must not disappear at an if-join");
 }
 #[test]
 fn returning_arm_cannot_poison_live_branch_ownership(){
  let source=r#"
   main(flag:bool) ->
    value:String="hello",
    if flag -> begin
     print(value),
     return
     end end,
    print(value)
   .
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="UseAfterMove"),
   "an early-return branch must not poison its live sibling");
 }
 #[test]
 fn unreachable_statements_after_return_break_continue_are_not_scanned(){
  for source in [
   r#"main() -> value:String="hello",return,print(value),print(value)."#,
   r#"main() -> value:String="hello",while true{break,print(value),print(value)}."#,
   r#"main() -> value:String="hello",while true{continue,print(value),print(value)}."#,
  ]{
   assert!(!check(&parse(source).unwrap()).iter().any(|d|
    d.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn break_and_continue_moves_propagate_to_loop_successor(){
  // print is read-only; an ordinary call still consumes a String.
  for source in [
   r#"main() -> value:String="hello",while true{consume(value),break},print(value)."#,
   r#"main() -> value:String="hello",while true{consume(value),continue},print(value)."#,
   r#"main(flag:bool) -> value:String="hello",while true{
       if flag -> begin consume(value),break end; _ -> begin continue end end
      },print(value)."#,
   r#"main() -> value:String="hello",while true{
       while true{consume(value),break},break
      },print(value)."#,
  ]{
   let source=format!("consume(value:String) -> {{}}. {source}");
   assert!(check(&parse(&source).unwrap()).iter().any(|d|
    d.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn returning_exhaustive_match_arm_does_not_poison_following_path(){
  let source=r#"
   main(flag:bool) ->
    value:String="hello",
    case flag of
     true -> begin print(value),return end;
     false -> begin end
    end,
    print(value)
   .
  "#;
  assert!(!check(&parse(source).unwrap()).iter().any(|d|
   d.code=="UseAfterMove"));
 }
 #[test]
 fn match_branches_propagate_ownership_moves(){
  let ast=parse("main(flag:bool) -> value:String = \"hello\", case flag of true -> begin print(value) end; false -> begin taken = value end end, print(value) .").unwrap();
  assert!(check(&ast).iter().any(|d|d.code=="UseAfterMove"));
 }
 #[test]
 fn use_after_move(){
  let ast=parse("main() -> a:String = \"abc\", b = a, print(a) .").unwrap();
  assert!(check(&ast).iter().any(|error|error.code=="UseAfterMove"));
 }
 #[test]
 fn rejects_temporaries_and_actor_state_captured_during_await(){
  let borrowed=parse("async main() -> a:String=\"abc\", await write(&a) .").unwrap();
  assert!(check(&borrowed).iter().any(|e|e.code=="BorrowIntoAwait"));
  let state=parse("async main() -> await update(state.count) .").unwrap();
  assert!(check(&state).iter().any(|e|e.code=="ActorStateAcrossSuspend"));
 }
 #[test]
 fn borrow_across_await(){
  let ast=parse("async main() -> a:String = \"abc\", r = &a, await other() .").unwrap();
  assert!(check(&ast).iter().any(|error|error.code=="BorrowAcrossSuspend"));
 }
 #[test]
 fn awaited_copy_results_can_be_reused_without_annotations(){
  let ast=parse(r#"
   struct Point { value:u64 }
   async get():Point -> return Point{value:1}.
   async option():Option<u64> -> return Some(1).
   async main() ->
    point=await get(),copy=point,print_u64(point.value),
    result=await option(),second=result,third=result
   .
  "#).unwrap();
  assert!(check(&ast).is_empty());
 }
 #[test]
 fn awaited_owned_results_and_arguments_still_move(){
  for source in [
   "async get():String -> \"x\". async main() -> text=await get(),moved=text,print(text).",
   "async get():Result<u64,String> -> Ok(1). async main() -> result=await get(),moved=result,again=result.",
   "async take(text:String):u64 -> 1. async main() -> text=\"x\",result=await take(text),print(text).",
   "async main() -> value=await unknown(),moved=value,again=value.",
  ]{
   assert!(check(&parse(source).unwrap()).iter().any(|error|error.code=="UseAfterMove"),"{source}");
  }
 }
 #[test]
 fn awaited_containers_keep_owned_element_kinds_in_loop_analysis(){
  let ast=parse(r#"
   async get():Vec<String> -> return vec_new().
   async main(flag:bool) ->
    values=await get(),
    while flag{item=vec_remove(values,0),moved=item,print(item)}
   .
  "#).unwrap();
  assert!(check(&ast).iter().any(|error|error.code=="UseAfterMove"));
 }
 #[test]
 fn auto_readonly_borrows_for_std_and_user_helpers(){
  let ast=parse(r#"
   inspect(s:String):u64 -> return len(s).
   check_prefix(s:String,p:String):bool -> return str_starts_with(s,p) andalso len(s)>0.
   main():u64 ->
    doc:String="hello",
    a=std::json::get(doc,"a"),
    b=std::json::get(doc,"b"),
    p:String="he",
    ok=check_prefix(doc,p),
    n=inspect(doc)+inspect(doc)+inspect(p),
    if ok -> begin return n end end,
    return 0
   .
  "#).unwrap();
  let errors=check(&ast);
  assert!(errors.is_empty(),"{errors:?}");

  // Consuming helpers that return or store an owned parameter still move it.
  let consuming=parse(r#"
   take(s:String):String -> return s.
   main():String ->
    s:String="hi",
    a=take(s),
    b=take(s),
    return a
   .
  "#).unwrap();
  assert!(check(&consuming).iter().any(|e|e.code=="UseAfterMove"));
 }
 #[test]
 fn field_level_partial_moves_allow_disjoint_fields_and_reinit(){
  let disjoint=parse(r#"
   struct Pair{left:String,right:String}
   take(s:String):String -> return s.
   main():String ->
    p=Pair{left:"a",right:"b"},
    a=take(p.left),
    b=take(p.right),
    return str_concat(a,b)
   .
  "#).unwrap();
  assert!(check(&disjoint).is_empty(),"{:?}",check(&disjoint));

  let reinit=parse(r#"
   struct Pair{left:String,right:String}
   take(s:String):String -> return s.
   take_pair(p:Pair):String -> return p.left.
   main():String ->
    p=Pair{left:"a",right:"b"},
    _a=take(p.left),
    p.left="fresh",
    return take_pair(p)
   .
  "#).unwrap();
  assert!(check(&reinit).is_empty(),"{:?}",check(&reinit));

  let same_field=parse(r#"
   struct Pair{left:String,right:String}
   take(s:String):String -> return s.
   main():String ->
    p=Pair{left:"a",right:"b"},
    _a=take(p.left),
    return take(p.left)
   .
  "#).unwrap();
  assert!(check(&same_field).iter().any(|e|e.code=="UseAfterMove"));

  let whole_after_partial=parse(r#"
   struct Pair{left:String,right:String}
   take(s:String):String -> return s.
   take_pair(p:Pair):String -> return p.right.
   main():String ->
    p=Pair{left:"a",right:"b"},
    _a=take(p.left),
    return take_pair(p)
   .
  "#).unwrap();
  assert!(check(&whole_after_partial).iter().any(|e|e.code=="UseAfterMove"));
 }
 #[test]
 fn map_pattern_in_loop_does_not_move_map(){
  let ast=parse(r#"
   main():i64 ->
    m:Map<String,i64>=#{"k1"=>10,"k2"=>20},
    k="k2",
    acc=0,
    i=0,
    while i<10{
     acc=acc+case m of #{k:=v}->v;_->0 end,
     i=i+1
    },
    return acc
   .
  "#).unwrap();
  let errors=check(&ast);
  assert!(errors.is_empty(),"{errors:?}");
 }

 #[test]
 fn p0_1_sibling_scope_copy_to_owned_collision_never_marks_escaping_param_readonly() {
  // Exact P0-1 collision: sibling arm binds `x: i64 = 0` (Copy), subsequent arm binds `MyOpt::Val(x) -> x` (Owned)
  let ast = parse(r#"
   enum MyOpt { Val(String), Empty }
   leak(p: MyOpt, flag: bool): String ->
       _ = case flag of
           true -> x: i64 = 0, x;
           false -> 0
       end,
       case p of
           MyOpt::Val(x) -> x;
           MyOpt::Empty -> ""
       end.
   main(): {String, String} ->
       s = "hello" + "_world",
       opt = MyOpt::Val(s),
       r = leak(opt, true),
       r2 = str_concat(r, "_CORRUPTED"),
       orig = case opt of
           MyOpt::Val(inner) -> clone(inner);
           MyOpt::Empty -> "none"
       end,
       {orig, r2}.
  "#).unwrap();
  let ro = infer_readonly_params(&ast);
  assert_eq!(ro.get("leak"), Some(&vec![false, false]), "escaping p must not be inferred readonly");
  let errors = check(&ast);
  assert!(errors.iter().any(|e| e.code == "UseAfterMove"), "expected UseAfterMove on opt, got {errors:?}");

  // Structural Vec<i64> -> Vec<String> collision across sibling scopes
  let vec_collision = parse(r#"
   enum VecOpt { Val(Vec<String>), Empty }
   leak_elem(p: VecOpt, flag: bool): String ->
       if flag -> begin x: Vec<i64> = vec_new(), _ = len(x) end; _ -> begin end end,
       return case p of
           VecOpt::Val(x) -> x[0];
           VecOpt::Empty -> ""
       end
   .
  "#).unwrap();
  let ro_vec = infer_readonly_params(&vec_collision);
  assert_eq!(ro_vec.get("leak_elem"), Some(&vec![false, false]));
 }

 #[test]
 fn expr_assignment_binding_and_comprehension_taint_are_tracked_soundly() {
  // Expression-position `(x = s)` new variable binding cannot be moved twice,
  // and consuming `y = (x = s)` marks `x` moved so `x` and `y` cannot alias unmoved.
  let dbl_move = parse(r#"
   take(s: String) -> {}.
   main() ->
       s: String = "hello",
       _ = (x = s),
       take(x),
       take(x)
   .
  "#).unwrap();
  assert!(check(&dbl_move).iter().any(|e| e.code == "UseAfterMove"));

  let consume_assign = parse(r#"
   take(s: String) -> {}.
   main() ->
       s: String = "hello",
       y = (x = s),
       take(x),
       take(y)
   .
  "#).unwrap();
  assert!(check(&consume_assign).iter().any(|e| e.code == "UseAfterMove"));

  // Comprehension `[x || x <- xs]` escapes Owned elements (not readonly), while `[len(x) || x <- xs]` is readonly!
  let comp_prog = parse(r#"
   id_comp(xs: Vec<String>): Vec<String> -> [x || x <- xs].
   len_comp(xs: Vec<String>): Vec<u64> -> [str_len(x) || x <- xs].
  "#).unwrap();
  let ro = infer_readonly_params(&comp_prog);
  assert_eq!(ro.get("id_comp"), Some(&vec![false]));
  assert_eq!(ro.get("len_comp"), Some(&vec![true]));
 }

 #[test]
 fn non_converging_65_hop_loop_alias_chain_fails_closed_and_shadowed_match_restores_initial() {
  // Build a 66-hop reverse local assignment chain inside a `while` loop (`v66 = v65; ...; v1 = p`)
  // requiring > 64 iterations to reach `v66`, verifying fail-closed `readonly = false`.
  let mut body = String::from("deep_leak(p: String, n: i64): String ->\n");
   for i in 1..=66 {
    body.push_str(&format!("    v{i}: String = \"\",\n"));
   }
   body.push_str("    i: i64 = 0,\n    while i < n {\n");
   for i in (2..=66).rev() {
    body.push_str(&format!("        v{i} = v{},\n", i - 1));
   }
   body.push_str("        v1 = p,\n        i = i + 1\n    },\n    return v66.\n");
   let ast = parse(&body).unwrap();
  let ro = infer_readonly_params(&ast);
  assert_eq!(
   ro.get("deep_leak"),
   Some(&vec![false, false]),
   "66-hop reverse loop alias chain exceeding 64 taint rounds must fail closed"
  );

  // `scan_match_with_mode` shadowing outer moved binding `x` in `Some(x)` must restore outer `x.moved == true`
  let shadow_ast = parse(r#"
   take(s: String) -> {}.
   main(opt: Option<String>) ->
       x: String = "outer",
       take(x),
       case opt of
           Some(x) -> begin print(x) end;
           None -> begin end
       end,
       print(x)
   .
  "#).unwrap();
  let diags = check(&shadow_ast);
  assert!(
   diags.iter().any(|d| d.code == "UseAfterMove"),
   "inner pattern `Some(x)` must not resurrect outer moved `x` after match exit: {diags:?}"
  );
 }

 #[test]
 fn try_catch_after_rejects_fault_edge_move_but_allows_cow_and_readonly_borrows() {
  let bad_catch = parse(r#"
   consume(v: Vec<i64>): Vec<i64> -> vec_push(v, 99), v.
   f(x: i64): u64 ->
    v: Vec<i64> = [1, 2, 3],
    try
     _n = consume(v),
     _q = 10 / x,
     v = [9],
     len(v)
    catch
     _ -> len(v)
    end.
  "#).expect("parse bad_catch");
  let diags = check(&bad_catch);
  assert!(
   diags.iter().any(|d| d.code == "UseAfterMove"),
   "move before fault point must not be masked by post-fault reinit: {diags:?}"
  );

  let bad_post = parse(r#"
   consume(v: Vec<i64>): Vec<i64> -> vec_push(v, 99), v.
   f(x: i64): u64 ->
    v: Vec<i64> = [1, 2, 3],
    _r = try
     _n = consume(v),
     10 / x
    catch
     _ -> 0
    end,
    len(v).
  "#).expect("parse bad_post");
  let diags_post = check(&bad_post);
  assert!(
   diags_post.iter().any(|d| d.code == "UseAfterMove"),
   "post-try read after catch recovery must see moved v: {diags_post:?}"
  );

  let good_cow = parse(r#"
   peek(v: Vec<i64>): u64 -> len(v).
   f(x: i64): u64 ->
    v: Vec<i64> = [1, 2, 3],
    r = try
     vec_push(v, 4),
     if 10 / x > 0 -> peek(v); _ -> 0u64 end
    catch
     _ -> peek(v)
    after
     vec_push(v, 5)
    end,
    r + len(v).
  "#).expect("parse good_cow");
  let diags_good = check(&good_cow);
  assert!(
   diags_good.is_empty(),
   "in-place CoW mutation and readonly borrow across try/catch/after must pass without clone: {diags_good:?}"
  );
 }
}
