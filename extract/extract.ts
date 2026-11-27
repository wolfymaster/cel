import { ModuleResolutionKind, Project } from "ts-morph";

export type SymbolInfo = { path: string; name: string; kind: string; hash: string };
export type Extraction = {
  modules: string[];
  symbols: SymbolInfo[];
  imports: { from: string; to: string }[];
};

// Hash of the declaration text with whitespace collapsed and its own name
// masked, so a pure rename keeps the hash. Signature is part of the text.
export function bodyHash(text: string, name: string): string {
  const masked = text.replace(new RegExp(`\\b${name.replace(/\W/g, "")}\\b`, "g"), "$N");
  return Bun.hash(masked.replace(/\s+/g, " ").trim()).toString(16);
}

export function extract(dir: string): Extraction {
  const project = new Project({
    skipAddingFilesFromTsConfig: true,
    compilerOptions: { moduleResolution: ModuleResolutionKind.Node10 },
  });
  project.addSourceFilesAtPaths([`${dir}/**/*.ts`, `!${dir}/**/node_modules/**`, `!${dir}/**/*.d.ts`]);
  const rel = (abs: string) => abs.slice(dir.length + 1);
  const files = project.getSourceFiles().sort((a, b) => a.getFilePath().localeCompare(b.getFilePath()));
  const out: Extraction = { modules: [], symbols: [], imports: [] };

  for (const sf of files) {
    const path = rel(sf.getFilePath());
    out.modules.push(path);
    for (const [name, decls] of sf.getExportedDeclarations()) {
      const own = decls.filter((d) => d.getSourceFile() === sf);
      if (own.length === 0) {
        continue;
      }
      const d = own[own.length - 1]; // overloads: implementation comes last
      out.symbols.push({ path, name, kind: d.getKindName(), hash: bodyHash(d.getText(), name) });
    }
    const seen = new Set<string>();
    for (const decl of [...sf.getImportDeclarations(), ...sf.getExportDeclarations()]) {
      const target = decl.getModuleSpecifierSourceFile();
      if (!target || target.getFilePath().includes("node_modules")) {
        continue;
      }
      seen.add(rel(target.getFilePath()));
    }
    for (const to of [...seen].sort()) {
      out.imports.push({ from: path, to });
    }
  }
  return out;
}
