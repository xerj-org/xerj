//! The whole way of a new advisory, on a small repository: find it, resolve its fix, lock it, build its records.

use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use anyhow::{ensure, Result};
use serde_json::Value;
use xerj_labels::advisory::{build, fetch, update, BuildInputs, Lock, Upstream};

const LIST: &str = "https://www.freebsd.org/security/advisories/";
const OLD: &str = "#include <sys/param.h>\n\nstatic int\nget(struct softc *sc, int i)\n{\n\n\treturn (sc->tab[i]);\n}\n";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Serves one page per address, and lets git fetch from the local "remote".
struct Site {
    pages: Vec<(String, String)>,
    asked: Mutex<Vec<String>>,
}

impl Upstream for Site {
    fn get(&self, url: &str) -> Result<Option<Vec<u8>>> {
        self.asked.lock().unwrap().push(url.to_owned());
        Ok(self
            .pages
            .iter()
            .find(|(u, _)| u == url)
            .map(|(_, body)| body.clone().into_bytes()))
    }

    fn git_fetch(&self, repo: &Path, args: &[&str], stdin: &[u8]) -> Result<()> {
        ensure!(stdin.is_empty(), "no blob is missing in a full clone");
        git(repo, args);
        Ok(())
    }
}

fn advisory(revision: &str) -> String {
    format!(
        "Topic:          Missing bounds check\nCategory:       core\nModule:         foo\nAnnounced:      2019-05-14\n\
         Affects:        All supported versions\nCorrected:      2019-05-14 10:00:00 UTC (stable/12, 12.0-STABLE)\n\n\
         I.   Background\n\nfoo\n\nII.  Problem Description\n\nAn index is not validated.\n\n\
         III. Impact\n\nout of bounds read\n\nVI.  Correction details\n\nstable/12/      {revision}\n"
    )
}

struct World {
    dir: tempfile::TempDir,
    site: Site,
    class_rules: Value,
    c_rules: Value,
}

impl World {
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("sys/dev/foo")).unwrap();
        git(&src, &["init", "-q", "-b", "stable/12"]);
        let file = src.join("sys/dev/foo/foo.c");
        std::fs::write(&file, OLD).unwrap();
        git(&src, &["add", "."]);
        git(&src, &["commit", "-qm", "import"]);
        std::fs::write(
            &file,
            OLD.replace("{\n\n", "{\n\n\tif (i >= NTAB)\n\t\treturn (-1);\n"),
        )
        .unwrap();
        git(&src, &["commit", "-qam", "foo: check the index"]);
        git(
            &src,
            &[
                "notes",
                "add",
                "-m",
                "svn path=/stable/12/; revision=347594",
            ],
        );
        git(
            &src,
            &["update-ref", "refs/remotes/origin/stable/12", "HEAD"],
        );
        git(
            &src,
            &["config", "remote.origin.url", src.to_str().unwrap()],
        );
        let hash = git(&src, &["rev-parse", "HEAD"]);

        let page = |id: &str, body: String| (format!("{LIST}FreeBSD-{id}.asc"), body);
        let list =
            "<a href=\"FreeBSD-SA-19:07.foo.asc\">x</a> <a href='FreeBSD-SA-19:08.bar.asc'> \
                    FreeBSD-SA-19:08.bar.asc <a href='FreeBSD-SA-00:01.port.asc'>";
        let pages = vec![
            (LIST.to_owned(), list.to_owned()),
            page("SA-19:07.foo", advisory("r347594")),
            page("SA-19:08.bar", advisory(&hash[..12])),
            page(
                "SA-00:01.port",
                "Topic: x\nCategory: ports\nAnnounced: 2000-01-01\n".to_owned(),
            ),
        ];
        let rules = |text: &str| serde_json::from_str(text).unwrap();
        World {
            dir,
            site: Site {
                pages,
                asked: Mutex::default(),
            },
            class_rules: rules(include_str!("../sources/freebsd-kernel/bug-classes.json")),
            c_rules: xerj_labels::builtin::stack("freebsd-kernel")
                .unwrap()
                .c_rules(),
        }
    }

    fn with_inputs<T>(&self, lock: &Lock, run: impl Fn(&BuildInputs) -> T) -> T {
        let path = |name| self.dir.path().join(name);
        run(&BuildInputs {
            src_git: &path("src"),
            advisories_dir: &path("advisories"),
            patches_dir: &path("patches"),
            lock,
            class_rules: &self.class_rules,
            c_rules: &self.c_rules,
            cache_dir: &path("cache"),
        })
    }
}

#[test]
fn new_advisories_are_locked_and_built() {
    let world = World::new();
    let (lock, built) = world
        .with_inputs(&Lock::default(), |i| update(i, &world.site))
        .unwrap();

    assert_eq!(
        lock.ids().collect::<Vec<_>>(),
        ["SA-00:01.port", "SA-19:07.foo", "SA-19:08.bar"]
    );
    assert_eq!(lock.get("SA-00:01.port").unwrap().method, "ports");
    let (svn, git) = (
        lock.get("SA-19:07.foo").unwrap(),
        lock.get("SA-19:08.bar").unwrap(),
    );
    assert_eq!((svn.method.as_str(), git.method.as_str()), ("svn", "git"));
    assert_eq!(
        (&svn.branch, svn.commits.len()),
        (&"stable/12".to_owned(), 1)
    );
    assert_eq!(svn.functions, ["sys/dev/foo/foo.c:get"]);
    assert_eq!(
        lock.to_text(),
        Lock::parse(&lock.to_text()).unwrap().to_text()
    );

    assert_eq!(built.advisories.len(), 3);
    assert_eq!(built.advisories[1]["fix_code"], "full");
    let bug = &built.bugs[0];
    assert_eq!(bug["_id"], "SA-19:07.foo:sys/dev/foo/foo.c:get");
    assert_eq!(
        bug["added_guards"],
        serde_json::json!(["bounds-check: i >= NTAB"])
    );
    assert_eq!(
        (bug["change"].as_str(), bug["parse"].as_str()),
        (Some("modified"), Some("ast"))
    );

    // The same lock gives the same records, without asking for anything again.
    let asked = world.site.asked.lock().unwrap().len();
    world.with_inputs(&lock, |i| {
        fetch(i, &world.site).unwrap();
        let again = build(i).unwrap();
        assert_eq!(
            (again.advisories, again.bugs),
            (built.advisories.clone(), built.bugs.clone())
        );
    });
    assert_eq!(world.site.asked.lock().unwrap().len(), asked);
}

#[test]
fn inputs_must_match_the_lock() {
    let mut world = World::new();
    let (lock, _) = world
        .with_inputs(&Lock::default(), |i| update(i, &world.site))
        .unwrap();
    let file = world.dir.path().join("advisories/FreeBSD-SA-19:07.foo.asc");

    std::fs::write(&file, "Topic: something else\n").unwrap();
    let error = world.with_inputs(&lock, |i| build(i).err().unwrap().to_string());
    assert!(
        error.contains("SA-19:07.foo: the file differs from the lock"),
        "{error}"
    );

    // A changed download is refused and not stored.
    std::fs::remove_file(&file).unwrap();
    world.site.pages[1].1.push_str("edited later\n");
    let error = world.with_inputs(&lock, |i| fetch(i, &world.site).unwrap_err().to_string());
    assert!(error.contains("differs from the lock"), "{error}");
    assert!(!file.exists());
}
