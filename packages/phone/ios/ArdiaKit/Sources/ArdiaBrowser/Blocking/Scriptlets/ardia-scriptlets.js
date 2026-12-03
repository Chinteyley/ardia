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

  const braceQuantifier = /\{(\d+)(,(\d*))?\}/y;
  const repeatsAGroupThatVaries = (source, unicode, nestedClasses) => {
    const outer = [];
    let varies = false;
    const quantifierAt = (at) => {
      const c = source[at];
      let found;
      let end = at + 1;
      if (c === "*" || c === "+") found = { repeats: true, varies: true };
      else if (c === "?") found = { repeats: false, varies: true };
      else if (c === "{") {
        braceQuantifier.lastIndex = at;
        const brace = braceQuantifier.exec(source);
        if (!brace) return null;
        end = braceQuantifier.lastIndex;
        const unbounded = brace[2] !== undefined && brace[3] === "";
        const most = brace[2] === undefined ? +brace[1] : unbounded ? Infinity : +brace[3];
        found = { repeats: most > 1, varies: most !== +brace[1] };
      } else return null;
      found.end = source[end] === "?" ? end + 1 : end;
      return found;
    };
    const skipBraces = (at) => {
      while (at < source.length && source[at] !== "}") at += source[at] === "\\" ? 2 : 1;
      return at;
    };
    for (let i = 0; i < source.length; i++) {
      const c = source[i];
      if (c === "\\") {
        const escaped = source[++i];
        if ((escaped >= "1" && escaped <= "9") || escaped === "k" || (nestedClasses && escaped === "p")) varies = true;
        if (unicode && "pPu".includes(escaped) && source[i + 1] === "{") i = skipBraces(i + 1);
      } else if (c === "[") {
        let depth = 1;
        while (depth > 0 && ++i < source.length) {
          if (source[i] === "\\") {
            if (nestedClasses && (source[i + 1] === "q" || source[i + 1] === "p")) varies = true;
            i = unicode && "pPuq".includes(source[i + 1]) && source[i + 2] === "{" ? skipBraces(i + 2) : i + 1;
          } else if (source[i] === "]") depth--;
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
        const quantifier = quantifierAt(i + 1);
        if (varies && quantifier && quantifier.repeats) return true;
        varies = outer.pop() || varies || (quantifier !== null && quantifier.varies);
        if (quantifier) i = quantifier.end - 1;
      } else if (c === "|") {
        varies = true;
      } else {
        const quantifier = quantifierAt(i);
        if (quantifier) {
          varies = varies || quantifier.varies;
          i = quantifier.end - 1;
        }
      }
    }
    return false;
  };
  const toRegExp = (pattern) => {
    const literal = /^\/(.+)\/([dgimsuvy]*)$/.exec(pattern);
    if (!literal) return new RegExp(pattern.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"));
    const [, source, flags] = literal;
    try {
      new RegExp(source, flags);
    } catch (e) {
      return null;
    }
    if (repeatsAGroupThatVaries(source, /[uv]/.test(flags), flags.includes("v"))) return null;
    return new RegExp(source, flags.replace(/[gy]/g, ""));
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
