use proc_macro::{Delimiter, Spacing, TokenStream, TokenTree};

pub const LARGEST_KEY_FIELDS: usize = 2;
const COMPARISONS: [&str; 6] = ["==", "!=", "<", ">", "<=", ">="];

pub enum Kind {
    Count,
    Sum,
    Histogram,
}

pub struct Aggregation {
    pub name: String,
    pub kind: Kind,
    pub keys: Vec<String>,
    pub value: Option<String>,
}

pub struct Condition {
    pub field: String,
    pub comparison: String,
    pub literal: String,
}

pub struct Clause {
    pub group: String,
    pub event: String,
    pub own_process_only: bool,
    pub conditions: Vec<Condition>,
    pub aggregations: Vec<Aggregation>,
}

impl Clause {
    pub fn fields(&self) -> Vec<&str> {
        let mut fields: Vec<&str> = Vec::new();
        let referenced = self
            .conditions
            .iter()
            .map(|condition| condition.field.as_str())
            .chain(self.aggregations.iter().flat_map(|aggregation| {
                aggregation
                    .keys
                    .iter()
                    .chain(&aggregation.value)
                    .map(String::as_str)
            }));
        for field in referenced {
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        fields
    }

    pub fn field_index(&self, field: &str) -> usize {
        self.fields()
            .iter()
            .position(|known| *known == field)
            .expect("field was collected from this clause")
    }
}

struct Cursor {
    tokens: Vec<TokenTree>,
    position: usize,
}

impl Cursor {
    fn new(stream: TokenStream) -> Self {
        Self {
            tokens: stream.into_iter().collect(),
            position: 0,
        }
    }

    fn finished(&self) -> bool {
        self.position >= self.tokens.len()
    }

    fn next(&mut self) -> Option<TokenTree> {
        let token = self.tokens.get(self.position).cloned();
        self.position += 1;
        token
    }

    fn ident(&mut self, what: &str) -> Result<String, String> {
        match self.next() {
            Some(TokenTree::Ident(ident)) => Ok(ident.to_string()),
            other => Err(format!("expected {what}, found {}", shown(other))),
        }
    }

    fn keyword(&mut self, keyword: &str) -> Result<(), String> {
        match self.ident(keyword)? {
            found if found == keyword => Ok(()),
            found => Err(format!("expected `{keyword}`, found `{found}`")),
        }
    }

    fn punctuation(&mut self) -> String {
        let mut run = String::new();
        while let Some(TokenTree::Punct(punct)) = self.tokens.get(self.position) {
            run.push(punct.as_char());
            self.position += 1;
            if punct.spacing() == Spacing::Alone {
                break;
            }
        }
        run
    }

    fn expect_punctuation(&mut self, expected: &str) -> Result<(), String> {
        match self.punctuation() {
            found if found == expected => Ok(()),
            found => Err(format!("expected `{expected}`, found `{found}`")),
        }
    }

    fn group(&mut self, delimiter: Delimiter, what: &str) -> Result<TokenStream, String> {
        match self.next() {
            Some(TokenTree::Group(group)) if group.delimiter() == delimiter => Ok(group.stream()),
            other => Err(format!("expected {what}, found {}", shown(other))),
        }
    }

    fn at_group(&self, delimiter: Delimiter) -> bool {
        matches!(self.tokens.get(self.position), Some(TokenTree::Group(group)) if group.delimiter() == delimiter)
    }

    fn at_punctuation(&self, character: char) -> bool {
        matches!(self.tokens.get(self.position), Some(TokenTree::Punct(punct)) if punct.as_char() == character)
    }
}

fn shown(token: Option<TokenTree>) -> String {
    token.map_or_else(
        || "the end of the probes".to_string(),
        |token| format!("`{token}`"),
    )
}

fn conditions(cursor: &mut Cursor, clause: &mut Clause) -> Result<(), String> {
    cursor.expect_punctuation("/")?;
    loop {
        let field = cursor.ident("a field name or `own_process`")?;
        if field == "own_process" {
            clause.own_process_only = true;
        } else {
            let comparison = cursor.punctuation();
            if !COMPARISONS.contains(&comparison.as_str()) {
                return Err(format!(
                    "expected a comparison after `{field}`, found `{comparison}`"
                ));
            }
            let literal = match cursor.next() {
                Some(TokenTree::Literal(literal)) => literal.to_string(),
                other => return Err(format!("expected a whole number, found {}", shown(other))),
            };
            clause.conditions.push(Condition {
                field,
                comparison,
                literal,
            });
        }
        match cursor.punctuation().as_str() {
            "&&" => continue,
            "/" => return Ok(()),
            other => return Err(format!("expected `&&` or `/`, found `{other}`")),
        }
    }
}

fn keys(cursor: &mut Cursor) -> Result<Vec<String>, String> {
    if !cursor.at_group(Delimiter::Bracket) {
        return Ok(Vec::new());
    }
    let mut inside = Cursor::new(cursor.group(Delimiter::Bracket, "`[`")?);
    let mut keys = Vec::new();
    while !inside.finished() {
        keys.push(inside.ident("a key field")?);
        if !inside.finished() {
            inside.expect_punctuation(",")?;
        }
    }
    if keys.is_empty() || keys.len() > LARGEST_KEY_FIELDS {
        return Err(format!("a key has one to {LARGEST_KEY_FIELDS} fields"));
    }
    Ok(keys)
}

fn aggregation(cursor: &mut Cursor) -> Result<Aggregation, String> {
    cursor.expect_punctuation("@")?;
    let name = cursor.ident("an aggregation name")?;
    let keys = keys(cursor)?;
    cursor.expect_punctuation("=")?;
    let function = cursor.ident("`count`, `sum` or `hist`")?;
    let mut argument = Cursor::new(cursor.group(Delimiter::Parenthesis, "`(`")?);
    let (kind, value) = match function.as_str() {
        "count" if argument.finished() => (Kind::Count, None),
        "count" => return Err("`count()` takes nothing".into()),
        "sum" => (Kind::Sum, Some(argument.ident("the field to sum")?)),
        "hist" if keys.is_empty() => (
            Kind::Histogram,
            Some(argument.ident("the field to distribute")?),
        ),
        "hist" => return Err("`hist` cannot have a key yet".into()),
        other => {
            return Err(format!(
                "expected `count`, `sum` or `hist`, found `{other}`"
            ));
        }
    };
    cursor.expect_punctuation(";")?;
    Ok(Aggregation {
        name,
        kind,
        keys,
        value,
    })
}

fn clause(cursor: &mut Cursor) -> Result<Clause, String> {
    cursor.keyword("tracepoint")?;
    let group = cursor.ident("a tracepoint group")?;
    cursor.expect_punctuation(":")?;
    let mut clause = Clause {
        group,
        event: cursor.ident("a tracepoint name")?,
        own_process_only: false,
        conditions: Vec::new(),
        aggregations: Vec::new(),
    };
    if cursor.at_punctuation('/') {
        conditions(cursor, &mut clause)?;
    }
    let mut body = Cursor::new(cursor.group(Delimiter::Brace, "`{`")?);
    while !body.finished() {
        clause.aggregations.push(aggregation(&mut body)?);
    }
    if clause.aggregations.is_empty() {
        return Err(format!("{}:{} records nothing", clause.group, clause.event));
    }
    Ok(clause)
}

pub fn parse(probes: TokenStream) -> Result<Vec<Clause>, String> {
    let mut cursor = Cursor::new(probes);
    let mut clauses = Vec::new();
    while !cursor.finished() {
        clauses.push(clause(&mut cursor)?);
    }
    let mut names: Vec<&str> = clauses
        .iter()
        .flat_map(|clause| &clause.aggregations)
        .map(|aggregation| aggregation.name.as_str())
        .collect();
    names.sort_unstable();
    if let Some(repeated) = names.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(format!("@{} is assigned twice", repeated[0]));
    }
    Ok(clauses)
}

pub fn program_name(clause_index: usize) -> String {
    format!("tracekit_probe_{clause_index}")
}

pub fn layout_map_name(clause_index: usize) -> String {
    format!("tracekit_layout_{clause_index}")
}

pub fn aggregation_map_name(aggregation: &Aggregation) -> String {
    format!("tracekit_{}", aggregation.name)
}

fn string_list<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let quoted: Vec<String> = items.map(|item| format!("{item:?}")).collect();
    format!("&[{}]", quoted.join(", "))
}

pub fn description(clauses: &[Clause]) -> String {
    let clauses: Vec<String> = clauses
        .iter()
        .enumerate()
        .map(|(index, clause)| {
            let aggregations: Vec<String> = clause
                .aggregations
                .iter()
                .map(|aggregation| {
                    format!(
                        "::tracekit::ProbeAggregation {{ name: {:?}, map: {:?}, kind: ::tracekit::AggregationKind::{}, keys: {}, value: {:?} }}",
                        aggregation.name,
                        aggregation_map_name(aggregation),
                        match aggregation.kind {
                            Kind::Count => "Count",
                            Kind::Sum => "Sum",
                            Kind::Histogram => "Histogram",
                        },
                        string_list(aggregation.keys.iter().map(String::as_str)),
                        aggregation.value,
                    )
                })
                .collect();
            format!(
                "::tracekit::ProbeClause {{ program: {:?}, layout_map: {:?}, group: {:?}, event: {:?}, fields: {}, aggregations: &[{}] }}",
                program_name(index),
                layout_map_name(index),
                clause.group,
                clause.event,
                string_list(clause.fields().into_iter()),
                aggregations.join(", "),
            )
        })
        .collect();
    format!("&[{}]", clauses.join(", "))
}

const KERNEL_SUPPORT: &str = r#"
mod tracekit_support {
    use aya_ebpf::helpers::bpf_get_current_pid_tgid;
    use aya_ebpf::maps::{Array, PerCpuArray, PerCpuHashMap};
    use aya_ebpf::programs::TracePointContext;

    const LARGEST_FIELD_OFFSET: u32 = 0xfff;
    const SUB_BUCKETS_PER_DOUBLING: u64 = 8;

    pub fn field(ctx: &TracePointContext, layout: &Array<u32>, index: u32) -> Option<u64> {
        let offset = (*layout.get(1 + 2 * index)? & LARGEST_FIELD_OFFSET) as usize;
        match *layout.get(2 + 2 * index)? {
            1 => unsafe { ctx.read_at::<u8>(offset) }.ok().map(u64::from),
            2 => unsafe { ctx.read_at::<u16>(offset) }.ok().map(u64::from),
            4 => unsafe { ctx.read_at::<u32>(offset) }.ok().map(u64::from),
            8 => unsafe { ctx.read_at::<u64>(offset) }.ok(),
            _ => None,
        }
    }

    pub fn in_own_process(layout: &Array<u32>) -> Option<bool> {
        Some((bpf_get_current_pid_tgid() >> 32) as u32 == *layout.get(0)?)
    }

    pub fn add(map: &PerCpuHashMap<[u64; 2], u64>, key: [u64; 2], amount: u64) {
        match map.get_ptr_mut(&key) {
            Some(total) => unsafe { *total += amount },
            None => {
                let _ = map.insert(&key, &amount, 0);
            }
        }
    }

    fn bucket(value: u64) -> u32 {
        if value < SUB_BUCKETS_PER_DOUBLING {
            return value as u32;
        }
        let exponent = 63 - value.leading_zeros() as u64;
        let sub_bucket = (value >> (exponent - 3)) & (SUB_BUCKETS_PER_DOUBLING - 1);
        ((exponent - 2) * SUB_BUCKETS_PER_DOUBLING + sub_bucket) as u32
    }

    pub fn observe(map: &PerCpuArray<u64>, value: u64) {
        if let Some(count) = map.get_ptr_mut(bucket(value)) {
            unsafe { *count += 1 };
        }
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(link_section = "license")]
#[unsafe(no_mangle)]
static LICENSE: [u8; 13] = *b"Dual MIT/GPL\0";
"#;

const HISTOGRAM_SLOTS: u32 = 496;
const DISTINCT_KEYS: u32 = 10240;

fn key_expression(clause: &Clause, aggregation: &Aggregation) -> String {
    let mut parts: Vec<String> = aggregation
        .keys
        .iter()
        .map(|key| format!("field_{}", clause.field_index(key)))
        .collect();
    parts.resize(LARGEST_KEY_FIELDS, "0".to_string());
    format!("[{}]", parts.join(", "))
}

fn kernel_clause(index: usize, clause: &Clause) -> String {
    let layout = layout_map_name(index);
    let program = program_name(index);
    let fields = clause.fields();
    let mut code = format!(
        "#[allow(non_upper_case_globals)]\n#[::aya_ebpf::macros::map]\nstatic {layout}: ::aya_ebpf::maps::Array<u32> = ::aya_ebpf::maps::Array::with_max_entries({}, 0);\n",
        1 + 2 * fields.len()
    );
    for aggregation in &clause.aggregations {
        let map = aggregation_map_name(aggregation);
        let (kind, capacity) = match aggregation.kind {
            Kind::Histogram => ("PerCpuArray<u64>", HISTOGRAM_SLOTS),
            Kind::Count | Kind::Sum => ("PerCpuHashMap<[u64; 2], u64>", DISTINCT_KEYS),
        };
        let constructor = kind.split('<').next().expect("type has a name");
        code.push_str(&format!(
            "#[allow(non_upper_case_globals)]\n#[::aya_ebpf::macros::map]\nstatic {map}: ::aya_ebpf::maps::{kind} = ::aya_ebpf::maps::{constructor}::with_max_entries({capacity}, 0);\n"
        ));
    }
    code.push_str(&format!(
        "fn {program}_body(ctx: &::aya_ebpf::programs::TracePointContext) -> Option<()> {{\n"
    ));
    if clause.own_process_only {
        code.push_str(&format!(
            "    if !tracekit_support::in_own_process(&{layout})? {{ return None; }}\n"
        ));
    }
    for (field_index, _) in fields.iter().enumerate() {
        code.push_str(&format!(
            "    let field_{field_index} = tracekit_support::field(ctx, &{layout}, {field_index})?;\n"
        ));
    }
    for condition in &clause.conditions {
        code.push_str(&format!(
            "    if !(field_{} {} ({} as u64)) {{ return None; }}\n",
            clause.field_index(&condition.field),
            condition.comparison,
            condition.literal
        ));
    }
    for aggregation in &clause.aggregations {
        let map = aggregation_map_name(aggregation);
        let value = aggregation
            .value
            .as_ref()
            .map(|value| format!("field_{}", clause.field_index(value)));
        code.push_str(&match aggregation.kind {
            Kind::Count => format!(
                "    tracekit_support::add(&{map}, {}, 1);\n",
                key_expression(clause, aggregation)
            ),
            Kind::Sum => format!(
                "    tracekit_support::add(&{map}, {}, {});\n",
                key_expression(clause, aggregation),
                value.expect("sum has a field")
            ),
            Kind::Histogram => format!(
                "    tracekit_support::observe(&{map}, {});\n",
                value.expect("hist has a field")
            ),
        });
    }
    code.push_str("    Some(())\n}\n");
    code.push_str(&format!(
        "#[::aya_ebpf::macros::tracepoint]\npub fn {program}(ctx: ::aya_ebpf::programs::TracePointContext) -> u32 {{\n    let _ = {program}_body(&ctx);\n    0\n}}\n"
    ));
    code
}

pub fn kernel_code(clauses: &[Clause]) -> String {
    let mut code = KERNEL_SUPPORT.to_string();
    for (index, clause) in clauses.iter().enumerate() {
        code.push_str(&kernel_clause(index, clause));
    }
    code
}
