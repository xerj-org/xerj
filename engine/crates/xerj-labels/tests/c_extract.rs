//! Finding functions, their calls, shapes and trees. With cases for input no
//! compiler would accept.

mod c_common;
use c_common::{body, functions, rules};
use std::time::{Duration, Instant};
use xerj_labels::c::{parse_file, CRules, FunctionFacts, Initialiser, Parse};

const MIXED: &str = r#"
#include <sys/param.h>
static __inline int __unused
one(struct ip *ip __unused, int n)
{
	struct foo *f;

	TAILQ_FOREACH(f, &head, link) {
		if (f->x == n)
			memcpy(f->buf, mtod(m, struct ip *), n);
	}
	return (0);
}

int
two(a, b)
	int a;
	char *b;
{
	return (copyin(b, &a, sizeof(a)));
}

int
three(int x)
{
#ifdef FOO
	if (x) {
#else
	if (!x) {
#endif
		free(p, M_TEMP);
	}
	return (0);
}

DB_SHOW_COMMAND(thing, db_show_thing)
{
	db_printf("x");
}

int
four(void)
{
	ASSERT3U(a, ==, b);
	switch (x) {
	case 1 ... 5:
		return (1);
	}
	return (0);
}
"#;

fn calls(f: &FunctionFacts, name: &str) -> bool {
    f.calls.iter().any(|c| c == name)
}

#[test]
fn kernel_style_code() {
    let f = functions(MIXED);
    let names: Vec<&str> = f.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["one", "two", "three", "db_show_thing", "four"]);
    assert_eq!((f[0].line, f[0].end_line, f[0].parse), (3, 13, Parse::Ok));
    assert_eq!(f[0].params, ["struct ip *ip", "int n"]);
    assert!(f[0].is_static && !f[1].is_static);
    assert!(
        f[0].code.contains("TAILQ_FOREACH(f, &head, link)"),
        "code is the original text"
    );
    assert!(
        calls(&f[0], "memcpy") && calls(&f[0], "mtod"),
        "calls inside a loop macro"
    );
    assert!(calls(&f[1], "copyin"), "old-style definition");
    assert!(
        calls(&f[2], "free"),
        "braces that only balance in one configuration"
    );
    assert_eq!(f[4].parse, Parse::Ok, "operator arguments and case ranges");
}

#[test]
fn no_functions() {
    assert!(functions("int x;\n").is_empty());
    assert!(functions("").is_empty());
}

#[test]
fn text_that_is_not_ascii() {
    let f = functions("int\nf(void)\n{\n\tprintf(\"\u{e9}\u{20ac}\"); free(p, M_TEMP);\n}\n");
    assert!(f[0].code.contains("\u{e9}\u{20ac}"));
    assert_eq!(f[0].call_sites[1].line, 4);
    // Names that differ only in such letters stay apart.
    let f = functions("int\nf(void)\n{\n\tstruct o *\u{e9}, *\u{e8};\n\tfree(\u{e9}, M_TEMP);\n\t\u{e8}->x = 1;\n}\n");
    assert!(f[0].features.is_empty(), "{:?}", f[0].features);
}

#[test]
fn dangerous_calls() {
    let source = body(
        "int e;\ne = copyin(uap->a,\n    &x, sizeof(x));\nif (e == 0)\n\tmtx_unlock(&m);\npanic(\"x\");\nhelper(1);\n\
         sc->ops->go(sc);\nreturn (e);",
    );
    let f = &functions(&source.source())[0];
    let sinks: Vec<_> = f
        .call_sites
        .iter()
        .filter(|c| c.sink_class.is_some())
        .collect();
    let classes: Vec<_> = sinks
        .iter()
        .map(|c| c.sink_class.as_deref().unwrap())
        .collect();
    assert_eq!(f.sinks, ["copyin", "mtx_unlock", "panic"]);
    assert_eq!(classes, ["user-copyin", "lock-drop", "panic"]);
    assert_eq!(sinks[0].args, ["uap->a", "&x", "sizeof(x)"]);
    assert_eq!((sinks[0].line, sinks[0].col), (5, Some(5)));
    assert_eq!(
        sinks[0].snippet.as_deref(),
        Some("e = copyin(uap->a, &x, sizeof(x));")
    );
    assert!(sinks
        .iter()
        .all(|c| c.why.as_ref().is_some_and(|w| !w.is_empty())));
    assert!(calls(f, "->go") && calls(f, "helper"));

    let quoted = body("/* copyin(a, b, c) */\nx = \"copyin(a, b, c)\";\nreturn (0);");
    assert!(functions(&quoted.source())[0].sinks.is_empty());
}

#[test]
fn shapes_survive_renaming() {
    let shape = |s: c_common::Snippet| functions(&s.source())[0].shape.clone();
    let a = shape(
        body("int i;\nfor (i = 0; i < n; i++)\nfree(tab[i], M_TEMP);\nreturn (0);").args("int n"),
    );
    let b = body("int k;\nfor (k = 0; k < cnt; k++)\nfree(list[k], M_TEMP);\nreturn (0);")
        .args("int cnt");
    let c = body("if (n)\nmtx_lock(&x);\nwhile (n--)\ny(n);\nreturn (1);").args("int n");
    assert!(!a.is_empty() && a.is_sorted() && a.len() <= 256);
    assert_eq!(a, shape(b.name("bar")));
    let c = shape(c);
    assert!(a.iter().filter(|h| c.contains(h)).count() < a.len() / 2);
}

fn trees(source: &str) -> Vec<String> {
    let f = parse_file(source.as_bytes(), "x.c", rules(), true).functions;
    f.into_iter().map(|f| f.ast.unwrap()).collect()
}

#[test]
fn syntax_trees() {
    assert_eq!(
        trees("int\nf(int a)\n{\n\treturn (a + 1);\n}\n"),
        ["(function_definition:1 (primitive_type int) (function_declarator:2 (identifier f) (parameter_list \
          (parameter_declaration (primitive_type int) (identifier a)))) (compound_statement:3 (return_statement:4 \
          (parenthesized_expression (binary_expression \"+\" (identifier a) (number_literal 1))))))"]
    );
    let t = trees("int\nf(void)\n{\n\tx->y = \"a(b)\";\n}\n\nint\ng(void)\n{\n}\n");
    assert_eq!(t.len(), 2);
    assert!(t[0].contains("(field_expression \"->\" (identifier x) (field_identifier y))"));
    assert!(t[0].contains(r#""\"a(b)\"""#));
}

#[test]
fn registrations() {
    let source = "static struct cdevsw s = { .d_ioctl = (d_ioctl_t *)foo_ioctl, .d_name = \"x\" };\n\
                  SYSCTL_PROC(_a, OID_AUTO, b, F(1, 2), 0, 0, handler, \"I\", \"\");\nint\nf(void)\n{\n}\n";
    let i = parse_file(source.as_bytes(), "x.c", rules(), false).initialisers;
    assert_eq!(
        i[0],
        Initialiser::Field {
            field: "d_ioctl".into(),
            value: "foo_ioctl".into()
        }
    );
    let Initialiser::Macro { name, args } = &i[1] else {
        panic!("{i:?}")
    };
    assert_eq!(
        (name.as_str(), args[6].as_str(), args.len()),
        ("SYSCTL_PROC", "handler", 9)
    );
}

/// A user's own rules: two functions and nothing else.
#[test]
fn rules_with_only_functions() {
    let rules = CRules::from_value(&serde_json::json!({
        "functions": [{"name": "strcpy", "sink_class": "copy", "roles": ["unbounded_str"]}],
        "sink_classes": {"copy": {"why": "No bound."}}
    }))
    .unwrap();
    let f = parse_file(MIXED.as_bytes(), "x.c", &rules, true).functions;
    assert!(f.iter().any(|f| f.name == "two") && f.iter().all(|f| f.features.is_empty()));
    let f = &parse_file(
        b"void f(char *s) { char b[4]; strcpy(b, s); }",
        "x.c",
        &rules,
        false,
    )
    .functions[0];
    assert_eq!((f.sinks[0].as_str(), f.features.len()), ("strcpy", 0));
}

/// Input built to exhaust the stack or to make some step quadratic. Set `C_HOSTILE_SIZE` to look for the latter: ten
/// times the size should take about ten times as long.
#[test]
fn hostile_input_is_bounded() {
    let wrap = |s: String| format!("int f(int n, struct foo_args *uap)\n{{\n{s}\n}}\n");
    let n = std::env::var("C_HOSTILE_SIZE").map_or(3_000, |v| v.parse().unwrap());
    let cases = [
        (
            "parentheses",
            wrap(format!("x = {}1{};", "(".repeat(n), ")".repeat(n))),
        ),
        (
            "calls",
            wrap(format!("{}1{};", "memcpy(a, b, ".repeat(n), ")".repeat(n))),
        ),
        ("call chain", wrap(format!("f{};", "()".repeat(n)))),
        (
            "members",
            wrap(format!("free(a{}, M_TEMP); a->b->c = 1;", "->b".repeat(n))),
        ),
        (
            "masks",
            wrap(format!(
                "malloc({}n{}, M_TEMP, M_WAITOK);",
                "n & (".repeat(n),
                ")".repeat(n)
            )),
        ),
        (
            "blocks",
            wrap(format!(
                "{}free(p, M_TEMP);{} p->x = 1;",
                "if (n) {".repeat(n),
                "}".repeat(n)
            )),
        ),
        ("else", wrap("if (n) return (1); else ".repeat(n) + ";")),
        (
            "subscripts",
            wrap(format!("x = {}n{};", "a[".repeat(n), "]".repeat(n))),
        ),
        ("frees", wrap("free(p, M_TEMP); q = p + n; ".repeat(n))),
        (
            "locks",
            wrap("mtx_lock(&m); if (n) return (1); mtx_unlock(&m); ".repeat(n / 4)),
        ),
        ("unclosed heads", "f(void)\n{\n".repeat(n / 4)),
        (
            "unclosed heads, closed once",
            "f(void)\n{\n".repeat(n / 4) + "}\n",
        ),
        ("braces", "{\n".repeat(n)),
        ("errors", wrap("@ ) ( } { ; ".repeat(n))),
        ("conditionals", wrap("#if 0\n(\n#else\n".repeat(n))),
        ("ranges", wrap("case 1 ".to_owned() + &"... ".repeat(n))),
        ("loop macros", wrap("FOREACH(a, b) x; ".repeat(n))),
        ("zero bytes", wrap("\0".repeat(n))),
    ];
    for (what, source) in cases {
        let start = Instant::now();
        parse_file(source.as_bytes(), "x.c", rules(), true);
        println!("{what}: {:.2?}", start.elapsed());
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "{what} took {:?}",
            start.elapsed()
        );
    }
}

#[test]
fn any_bytes_are_accepted() {
    // A fixed pseudo-random stream, mixed with real code so that it gets past the first tests.
    let mut x = 1u32;
    for round in 0..200 {
        let mut source = MIXED.as_bytes().to_vec();
        for _ in 0..round {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let at = (x >> 8) as usize % source.len();
            source[at] = x as u8;
            if x & 0x40 == 0 {
                source.truncate(at.max(200));
            }
        }
        for f in parse_file(&source, "x.c", rules(), true).functions {
            assert!(f.start <= f.end && f.end as usize <= source.len());
        }
    }
}
