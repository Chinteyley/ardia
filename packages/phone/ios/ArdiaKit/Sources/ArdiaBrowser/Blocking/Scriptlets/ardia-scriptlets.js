((table) => {
  const hostname = location.hostname;
  if (!hostname) return;
  const regexpTest = RegExp.prototype.test;
  const reflectApply = Reflect.apply;
  const arrayFrom = Array.from;
  const reflectConstruct = Reflect.construct;
  const ProxyType = Proxy;
  const matches = (pattern, text) => reflectApply(regexpTest, pattern, [text]);
  const wholeNumber = /^-?\d+$/;
  const suffixes = [];
  for (let rest = hostname; rest.includes("."); rest = rest.slice(rest.indexOf(".") + 1)) suffixes.push(rest);
  const pick = (map) => suffixes.flatMap((host) => map[host] || []).map((at) => table.bodies[at]).filter(Array.isArray);
  const excepted = new Set(pick(table.exceptions || {}).map((body) => JSON.stringify(body)));
  if (excepted.has("[]")) return;
  const chosen = new Map();
  for (const body of pick(table.hosts || {})) {
    const key = JSON.stringify(body);
    if (!excepted.has(key)) chosen.set(key, body);
  }
  if (!chosen.size) return;

  const repeatsAGroupThatVaries = (source, nestedClasses) => {
    const outer = [];
    let varies = false;
    for (let i = 0; i < source.length; i++) {
      const c = source[i];
      if (c === "\\") {
        i++;
      } else if (c === "[") {
        let depth = 1;
        while (depth > 0 && ++i < source.length) {
          if (source[i] === "\\") i++;
          else if (source[i] === "]") depth--;
          else if (source[i] === "[" && nestedClasses) depth++;
        }
      } else if (c === "(") {
        outer.push(varies);
        varies = false;
        if (source[i + 1] === "?") {
          i++;
          if (source[i + 1] === "<" && (source[i + 2] === "=" || source[i + 2] === "!")) i += 2;
          else while (i + 1 < source.length && !":=!>".includes(source[i])) i++;
        }
      } else if (c === ")") {
        const next = source[i + 1];
        if (varies && (next === "*" || next === "+" || next === "{")) return true;
        varies = outer.pop() || varies || next === "*" || next === "+" || next === "?" || next === "{";
      } else if (c === "|" || c === "*" || c === "+" || c === "?" || c === "{") {
        varies = true;
      }
    }
    return false;
  };
  const toRegExp = (pattern) => {
    const literal = /^\/(.+)\/([dgimsuvy]*)$/.exec(pattern);
    if (!literal) return new RegExp(pattern.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
    if (repeatsAGroupThatVaries(literal[1], literal[2].includes("v"))) return null;
    try {
      return new RegExp(literal[1], literal[2].replace(/[gy]/g, ""));
    } catch (e) {
      return null;
    }
  };
  const options = (list) => {
    const out = {};
    for (let i = 0; i + 1 < list.length; i += 2) out[list[i]] = list[i + 1];
    return out;
  };
  const constant = (raw) => {
    switch (raw) {
      case "undefined": return { value: undefined };
      case "false": return { value: false };
      case "true": return { value: true };
      case "null": return { value: null };
      case "''": case "emptyStr": return { value: "" };
      case "[]": case "emptyArr": return { value: [] };
      case "{}": case "emptyObj": return { value: {} };
      case "noopFunc": return { value: function () {} };
      case "trueFunc": return { value: function () { return true; } };
      case "falseFunc": return { value: function () { return false; } };
    }
    if (matches(wholeNumber, raw)) return { value: parseInt(raw, 10) };
    if (raw.startsWith("json:") || raw.startsWith("repl:") || raw.startsWith("add:") || (raw.startsWith("{") && raw.endsWith("}"))) return null;
    return { value: raw };
  };
  const owner = (chain) => {
    const parts = chain.split(".");
    const prop = parts.pop();
    let target = globalThis;
    for (const part of parts) {
      target = target == null ? undefined : target[part];
      if (target == null) return null;
    }
    return typeof target[prop] === "function" ? { target, prop } : null;
  };

  const scriptlets = {
    "trusted-replace-argument": (chain = "", position = "", raw = "", ...rest) => {
      if (!chain || !matches(wholeNumber, position)) return;
      const found = owner(chain);
      const replacement = constant(raw);
      if (!found || !replacement) return;
      const index = parseInt(position, 10);
      if (rest.length % 2 !== 0) return;
      const extra = options(rest);
      if (Object.keys(extra).some((key) => key !== "condition")) return;
      const condition = extra.condition === undefined ? undefined : toRegExp(extra.condition);
      if (condition === null) return;
      const replaced = (args) => {
        const at = index >= 0 ? index : args.length + index;
        if (at < 0 || at >= args.length) return args;
        const value = args[at];
        if (condition !== undefined && !(typeof value === "string" && matches(condition, value))) return args;
        const out = arrayFrom(args);
        out[at] = replacement.value;
        return out;
      };
      const original = found.target[found.prop];
      found.target[found.prop] = new ProxyType(original, {
        apply(fn, self, args) {
          return reflectApply(fn, self, replaced(args));
        },
        construct(fn, args, target) {
          return reflectConstruct(fn, replaced(args), target);
        },
      });
    },
  };

  for (const [name, ...args] of chosen.values()) {
    const run = scriptlets[name];
    if (!run) continue;
    try { run(...args); } catch (e) {}
  }
})
