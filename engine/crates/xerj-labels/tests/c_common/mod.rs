//! Shared by the C tests: the FreeBSD rules and a builder for small functions.
#![allow(dead_code)] // Each test file uses a part of it.

use std::sync::LazyLock;
use xerj_labels::c::{parse_file, CRules, FunctionFacts};

pub fn raw_rules() -> serde_json::Value {
    xerj_labels::builtin::stack("freebsd-kernel")
        .unwrap()
        .c_rules()
}

pub fn rules() -> &'static CRules {
    static COMPILED: LazyLock<CRules> = LazyLock::new(|| CRules::from_value(&raw_rules()).unwrap());
    &COMPILED
}

pub fn functions(source: &str) -> Vec<FunctionFacts> {
    parse_file(source.as_bytes(), "x.c", rules(), false).functions
}

/// `static int NAME(ARGS) { BODY }`, by default a system call handler.
#[derive(Clone, Copy)]
pub struct Snippet {
    body: &'static str,
    args: &'static str,
    name: &'static str,
    before: &'static str,
}

pub fn body(body: &'static str) -> Snippet {
    Snippet {
        body,
        args: "struct thread *td, struct foo_args *uap",
        name: "foo",
        before: "",
    }
}

impl Snippet {
    pub fn args(self, args: &'static str) -> Self {
        Self { args, ..self }
    }

    pub fn name(self, name: &'static str) -> Self {
        Self { name, ..self }
    }

    pub fn before(self, before: &'static str) -> Self {
        Self { before, ..self }
    }

    pub fn source(&self) -> String {
        format!(
            "{}static int\n{}({})\n{{\n{}\n}}\n",
            self.before, self.name, self.args, self.body
        )
    }
}
