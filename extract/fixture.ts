import { mkdirSync, mkdtempSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";

export const w = (dir: string, path: string, body: string) => {
  mkdirSync(dirname(join(dir, path)), { recursive: true });
  writeFileSync(join(dir, path), body.trimStart());
};
export const mv = (dir: string, a: string, b: string) => {
  mkdirSync(dirname(join(dir, b)), { recursive: true });
  renameSync(join(dir, a), join(dir, b));
};
const rm = (dir: string, p: string) => rmSync(join(dir, p));

const fn = (name: string, salt: string) => `export function ${name}(x: number): number {
  const base = ${salt.length} * x + ${salt.charCodeAt(0)};
  if (base > 100) { return base - ${salt.charCodeAt(1)}; }
  return base + "${salt}".length;
}
`;

const APP = (imports: string[]) => `${imports.join("\n")}
export function main(): string { return "ok"; }
`;

export type Step = { name: string; apply: (dir: string) => void };

export const steps: Step[] = [
  {
    name: "c1 initial",
    apply: (d) => {
      w(d, "src/auth/login.ts", `
export type Session = { user: string; token: string };
export function login(user: string, pass: string): Session {
  if (pass.length < 8) { throw new Error("weak"); }
  return { user, token: user + ":" + pass.length };
}
export function logout(s: Session): boolean {
  return s.token.length > 0;
}
`);
      w(d, "src/util/format.ts", `
export function formatDate(d: Date): string {
  return d.getFullYear() + "-" + (d.getMonth() + 1) + "-" + d.getDate();
}
export function formatMoney(n: number): string {
  return "$" + n.toFixed(2).replace(/\\B(?=(\\d{3})+(?!\\d))/g, ",");
}
`);
      w(d, "src/util/mathx.ts", `
export function clamp(n: number, lo: number, hi: number): number {
  return Math.min(hi, Math.max(lo, n));
}
export function lerp(a: number, b: number, t: number): number {
  return a + (b - a) * t;
}
`);
      w(d, "src/util/strx.ts", `
export function slugify(s: string): string {
  return s.toLowerCase().replace(/[^a-z0-9]+/g, "-");
}
`);
      w(d, "src/util/bigutil.ts", ["a1", "a2", "a3", "b1", "b2", "b3"].map((n, i) => fn(n, "salt" + "xyzuvw"[i] + i)).join("\n"));
      w(d, "src/util/tiny1.ts", fn("t1a", "qa") + fn("t1b", "rb"));
      w(d, "src/util/tiny2.ts", fn("t2a", "sc") + fn("t2b", "td"));
      w(d, "src/app.ts", APP([
        `import { login } from "./auth/login";`,
        `import { formatDate } from "./util/format";`,
        `import { clamp } from "./util/mathx";`,
        `import { slugify } from "./util/strx";`,
        `import { a1 } from "./util/bigutil";`,
        `import { t1a } from "./util/tiny1";`,
        `import { t2a } from "./util/tiny2";`,
      ]));
    },
  },
  {
    name: "c2 file rename",
    apply: (d) => {
      mv(d, "src/util/format.ts", "src/util/formatting.ts");
      w(d, "src/app.ts", APP([
        `import { login } from "./auth/login";`,
        `import { formatDate } from "./util/formatting";`,
        `import { clamp } from "./util/mathx";`,
        `import { slugify } from "./util/strx";`,
        `import { a1 } from "./util/bigutil";`,
        `import { t1a } from "./util/tiny1";`,
        `import { t2a } from "./util/tiny2";`,
      ]));
    },
  },
  {
    name: "c3 file move across dirs",
    apply: (d) => {
      mv(d, "src/auth/login.ts", "src/core/auth/login.ts");
      w(d, "src/app.ts", APP([
        `import { login } from "./core/auth/login";`,
        `import { formatDate } from "./util/formatting";`,
        `import { clamp } from "./util/mathx";`,
        `import { slugify } from "./util/strx";`,
        `import { a1 } from "./util/bigutil";`,
        `import { t1a } from "./util/tiny1";`,
        `import { t2a } from "./util/tiny2";`,
      ]));
    },
  },
  {
    name: "c4 symbol rename",
    apply: (d) => {
      w(d, "src/util/formatting.ts", `
export function formatDate(d: Date): string {
  return d.getFullYear() + "-" + (d.getMonth() + 1) + "-" + d.getDate();
}
export function formatCurrency(n: number): string {
  return "$" + n.toFixed(2).replace(/\\B(?=(\\d{3})+(?!\\d))/g, ",");
}
`);
    },
  },
  {
    name: "c5 symbol deletion",
    apply: (d) => {
      w(d, "src/util/mathx.ts", `
export function clamp(n: number, lo: number, hi: number): number {
  return Math.min(hi, Math.max(lo, n));
}
`);
    },
  },
  {
    name: "c6 split one file into two",
    apply: (d) => {
      w(d, "src/util/bigutil.ts", ["a1", "a2", "a3"].map((n, i) => fn(n, "salt" + "xyzuvw"[i] + i)).join("\n"));
      w(d, "src/util/bigutil_b.ts", ["b1", "b2", "b3"].map((n, i) => fn(n, "salt" + "xyzuvw"[i + 3] + (i + 3))).join("\n"));
    },
  },
  {
    name: "c7 merge two files",
    apply: (d) => {
      rm(d, "src/util/tiny1.ts");
      rm(d, "src/util/tiny2.ts");
      w(d, "src/util/tiny.ts", fn("t1a", "qa") + fn("t1b", "rb") + fn("t2a", "sc") + fn("t2b", "td"));
      w(d, "src/app.ts", APP([
        `import { login } from "./core/auth/login";`,
        `import { formatDate } from "./util/formatting";`,
        `import { clamp } from "./util/mathx";`,
        `import { slugify } from "./util/strx";`,
        `import { a1 } from "./util/bigutil";`,
        `import { t1a, t2a } from "./util/tiny";`,
      ]));
    },
  },
  {
    name: "c8 new module",
    apply: (d) => {
      w(d, "src/feature/newmod.ts", fn("shiny", "zz") + fn("fresh", "yy"));
    },
  },
  {
    name: "c9 symbol rename plus body edit",
    apply: (d) => {
      w(d, "src/util/strx.ts", `
export function toSlug(s: string): string {
  return s.trim().toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
}
`);
    },
  },
];

const git = (dir: string, ...args: string[]) => {
  const r = Bun.spawnSync(["git", "-C", dir, "-c", "user.name=spike", "-c", "user.email=spike@example.invalid", "-c", "commit.gpgsign=false", ...args]);
  if (r.exitCode !== 0) {
    throw new Error(`git ${args.join(" ")}: ${r.stderr.toString()}`);
  }
  return r.stdout.toString().trim();
};

export function makeRepo(root: string): string {
  mkdirSync(root, { recursive: true });
  const dir = mkdtempSync(join(root, "repo-"));
  git(dir, "init", "-q", "-b", "main");
  return dir;
}
export function commit(dir: string, msg: string): string {
  git(dir, "add", "-A");
  git(dir, "commit", "-q", "-m", msg);
  return git(dir, "rev-parse", "HEAD");
}
