//! The nine-commit scripted history: renames, moves, a split, a merge, a deletion and a
//! rename-plus-edit, built in a throwaway git repository.

use std::fs;
use std::path::Path;
use std::process::Command;

pub const STEP_NAMES: [&str; 9] = [
    "c1 initial",
    "c2 file rename",
    "c3 file move across dirs",
    "c4 symbol rename",
    "c5 symbol deletion",
    "c6 split one file into two",
    "c7 merge two files",
    "c8 new module",
    "c9 symbol rename plus body edit",
];

fn write(dir: &Path, path: &str, body: &str) {
    let full = dir.join(path);
    fs::create_dir_all(full.parent().expect("fixture paths have a parent")).expect("create dir");
    fs::write(full, body.trim_start()).expect("write file");
}

fn mv(dir: &Path, from: &str, to: &str) {
    let target = dir.join(to);
    fs::create_dir_all(target.parent().expect("fixture paths have a parent")).expect("create dir");
    fs::rename(dir.join(from), target).expect("rename file");
}

fn rm(dir: &Path, path: &str) {
    fs::remove_file(dir.join(path)).expect("remove file");
}

/// A function whose body is unique per `salt`, so body hashes tell functions apart.
fn func(name: &str, salt: &str) -> String {
    let bytes = salt.as_bytes();
    format!(
        "export function {name}(x: number): number {{\n  const base = {} * x + {};\n  if (base > 100) {{ return base - {}; }}\n  return base + \"{salt}\".length;\n}}\n",
        salt.len(),
        bytes[0],
        bytes[1]
    )
}

fn big(names: &[&str], first_index: usize) -> String {
    let salts = "xyzuvw".as_bytes();
    names
        .iter()
        .enumerate()
        .map(|(i, name)| func(name, &format!("salt{}{}", salts[first_index + i] as char, first_index + i)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn app(imports: &[&str]) -> String {
    format!("{}\nexport function main(): string {{ return \"ok\"; }}\n", imports.join("\n"))
}

const FORMAT_DATE: &str = "export function formatDate(d: Date): string {\n  return d.getFullYear() + \"-\" + (d.getMonth() + 1) + \"-\" + d.getDate();\n}\n";
const MONEY_BODY: &str =
    "(n: number): string {\n  return \"$\" + n.toFixed(2).replace(/\\B(?=(\\d{3})+(?!\\d))/g, \",\");\n}\n";

pub fn apply_step(index: usize, dir: &Path) {
    let login = r#"import { login } from "./auth/login";"#;
    let core_login = r#"import { login } from "./core/auth/login";"#;
    let fmt = r#"import { formatDate } from "./util/format";"#;
    let formatting = r#"import { formatDate } from "./util/formatting";"#;
    let tail = [
        r#"import { clamp } from "./util/mathx";"#,
        r#"import { slugify } from "./util/strx";"#,
        r#"import { a1 } from "./util/bigutil";"#,
        r#"import { t1a } from "./util/tiny1";"#,
        r#"import { t2a } from "./util/tiny2";"#,
    ];
    let with_head = |head: &[&str]| app(&[head, &tail].concat());
    match index {
        0 => {
            write(
                dir,
                "src/auth/login.ts",
                "export type Session = { user: string; token: string };\nexport function login(user: string, pass: string): Session {\n  if (pass.length < 8) { throw new Error(\"weak\"); }\n  return { user, token: user + \":\" + pass.length };\n}\nexport function logout(s: Session): boolean {\n  return s.token.length > 0;\n}\n",
            );
            write(dir, "src/util/format.ts", &format!("{FORMAT_DATE}export function formatMoney{MONEY_BODY}"));
            write(
                dir,
                "src/util/mathx.ts",
                "export function clamp(n: number, lo: number, hi: number): number {\n  return Math.min(hi, Math.max(lo, n));\n}\nexport function lerp(a: number, b: number, t: number): number {\n  return a + (b - a) * t;\n}\n",
            );
            write(
                dir,
                "src/util/strx.ts",
                "export function slugify(s: string): string {\n  return s.toLowerCase().replace(/[^a-z0-9]+/g, \"-\");\n}\n",
            );
            write(dir, "src/util/bigutil.ts", &big(&["a1", "a2", "a3", "b1", "b2", "b3"], 0));
            write(dir, "src/util/tiny1.ts", &(func("t1a", "qa") + &func("t1b", "rb")));
            write(dir, "src/util/tiny2.ts", &(func("t2a", "sc") + &func("t2b", "td")));
            write(dir, "src/app.ts", &with_head(&[login, fmt]));
        }
        1 => {
            mv(dir, "src/util/format.ts", "src/util/formatting.ts");
            write(dir, "src/app.ts", &with_head(&[login, formatting]));
        }
        2 => {
            mv(dir, "src/auth/login.ts", "src/core/auth/login.ts");
            write(dir, "src/app.ts", &with_head(&[core_login, formatting]));
        }
        3 => write(dir, "src/util/formatting.ts", &format!("{FORMAT_DATE}export function formatCurrency{MONEY_BODY}")),
        4 => write(
            dir,
            "src/util/mathx.ts",
            "export function clamp(n: number, lo: number, hi: number): number {\n  return Math.min(hi, Math.max(lo, n));\n}\n",
        ),
        5 => {
            write(dir, "src/util/bigutil.ts", &big(&["a1", "a2", "a3"], 0));
            write(dir, "src/util/bigutil_b.ts", &big(&["b1", "b2", "b3"], 3));
        }
        6 => {
            rm(dir, "src/util/tiny1.ts");
            rm(dir, "src/util/tiny2.ts");
            write(
                dir,
                "src/util/tiny.ts",
                &(func("t1a", "qa") + &func("t1b", "rb") + &func("t2a", "sc") + &func("t2b", "td")),
            );
            write(
                dir,
                "src/app.ts",
                &app(&[
                    core_login,
                    formatting,
                    tail[0],
                    tail[1],
                    tail[2],
                    r#"import { t1a, t2a } from "./util/tiny";"#,
                ]),
            );
        }
        7 => write(dir, "src/feature/newmod.ts", &(func("shiny", "zz") + &func("fresh", "yy"))),
        8 => write(
            dir,
            "src/util/strx.ts",
            "export function toSlug(s: string): string {\n  return s.trim().toLowerCase().replace(/[^a-z0-9]+/g, \"-\").replace(/^-|-$/g, \"\");\n}\n",
        ),
        other => panic!("no fixture step {other}"),
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=spike", "-c", "user.email=spike@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("utf-8 git output").trim().to_string()
}

pub fn init_repo(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
}

/// Stages everything, commits and returns the new commit's sha.
pub fn commit_all(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}
