// Borg Code Mode persistent Bun worker for `runtime_exec` with runtime "javascript"/"typescript".
//
// Same control protocol as borg_worker.py (protocol.py): 4-byte big-endian length + UTF-8 JSON
// object frames on stdin/stdout, 16 MiB cap. The namespace is one persistent vm context, so
// top-level `var`s, assignments and functions survive across cells; code with top-level `await`
// runs inside an async wrapper (use globalThis.name = ... to keep values from such a cell).
// User output goes to the cell's captured console, never to the control stream.
"use strict";
const fs = require("node:fs");
const vm = require("node:vm");

const MAX_FRAME = 16 * 1024 * 1024;
const OUTPUT_LIMIT = 1024 * 1024;
const LIVE_OUTPUT_LIMIT = 64 * 1024;
const STARTED = Date.now();

// --- framing --------------------------------------------------------------------

function sleepMs(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

function writeFrame(message) {
  let body = Buffer.from(JSON.stringify(message), "utf8");
  if (body.length > MAX_FRAME) {
    body = Buffer.from(JSON.stringify({type: "result", id: message.id, command: message.command,
      ok: false, error_type: "ProtocolError",
      error: `frame of ${body.length} bytes exceeds the ${MAX_FRAME} byte limit`}), "utf8");
  }
  const frame = Buffer.alloc(4 + body.length);
  frame.writeUInt32BE(body.length, 0);
  body.copy(frame, 4);
  let offset = 0;
  while (offset < frame.length) {
    try {
      offset += fs.writeSync(1, frame, offset, frame.length - offset);
    } catch (error) {
      if (error && error.code === "EAGAIN") { sleepMs(2); continue; }
      process.exit(0);  // the host is gone
    }
  }
}

// --- cell state -----------------------------------------------------------------

let executionCount = 0;
let current = null;  // {id, out, err, cancel(reason)}
let nextCallId = 0;
const pending = new Map();
const checkpoints = {};

function rssBytes() {
  try { return process.memoryUsage().rss; } catch (_) { return 0; }
}

class BorgError extends Error {
  constructor(message) { super(message); this.name = "BorgError"; }
}
class BorgCancelledError extends Error {
  constructor(message) { super(message); this.name = "BorgCancelledError"; }
}

class Capture {
  constructor(stream, cellId) {
    this.stream = stream; this.cellId = cellId;
    this.text = ""; this.dropped = 0; this.liveLeft = LIVE_OUTPUT_LIMIT;
  }
  write(text) {
    const room = OUTPUT_LIMIT - this.text.length;
    const kept = room > 0 ? text.slice(0, room) : "";
    this.text += kept;
    this.dropped += text.length - kept.length;
    if (this.liveLeft > 0) {
      const preview = text.slice(0, this.liveLeft);
      this.liveLeft -= preview.length;
      writeFrame({type: "output", id: this.cellId, stream: this.stream, text: preview});
    }
  }
  result() {
    return this.dropped
      ? this.text + `\n[borg: ${this.stream} truncated, ${this.dropped} characters dropped]\n`
      : this.text;
  }
}

function formatValue(value) {
  if (typeof value === "string") return value;
  if (value !== null && typeof value === "object") {
    try { const text = JSON.stringify(value); if (text !== undefined) return text; } catch (_) { /* inspect */ }
  }
  if (typeof Bun !== "undefined" && typeof Bun.inspect === "function") return Bun.inspect(value);
  return String(value);
}

function emit(stream, values) {
  const text = values.map(formatValue).join(" ") + "\n";
  if (current) (stream === "stdout" ? current.out : current.err).write(text);
}

const runtimeConsole = {
  log: (...v) => emit("stdout", v), info: (...v) => emit("stdout", v), debug: (...v) => emit("stdout", v),
  warn: (...v) => emit("stderr", v), error: (...v) => emit("stderr", v),
};

// --- host bridge ----------------------------------------------------------------

function hostCall(operation, args) {
  const id = `c${++nextCallId}`;
  return new Promise((resolve, reject) => {
    pending.set(id, {resolve, reject});
    writeFrame({type: "host_call", id, operation, arguments: args ?? {}});
  });
}

function toolArguments(args, fields) {
  if (args !== undefined && args !== null && (typeof args !== "object" || Array.isArray(args))) {
    throw new TypeError("Borg tool arguments must be an object");
  }
  const merged = {...(args || {}), ...(fields || {})};
  if ("async_" in merged) {
    if ("async" in merged) throw new TypeError("use either async_ or async, not both");
    merged.async = merged.async_;
    delete merged.async_;
  }
  return merged;
}

const ALIASES = {read: "read_file", write: "write_file", edit: "edit_file", search: "search_files",
  list: "list_files", ls: "list_files", sh: "exec"};
const HOST_OPERATIONS = new Set(["read_file", "write_file", "edit_file", "search_files", "list_files",
  "inspect_image", "show_preview", "capabilities", "mcp_call", "mcp_tools", "history", "runtime_status",
  "runtime_checkpoint", "runtime_restore", "retrieval_adapter", "plugin_store", "borg_tool"]);

function route(name, args) {
  let operation = ALIASES[name] || name;
  if (operation === "exec" && typeof args === "string") args = {cmd: args};
  args = toolArguments(args);
  return HOST_OPERATIONS.has(operation)
    ? [operation, args]
    : ["borg_tool", {name: operation, arguments: args}];
}

function flatPaths(paths) {
  return paths.flat(Infinity).map(String);
}

const borg = {
  BorgError,
  CancelledError: BorgCancelledError,
  call: (operation, args = {}) => hostCall(operation, toolArguments(args)),
  tool: (name, args = {}, fields = undefined) => hostCall("borg_tool", {name, arguments: toolArguments(args, fields)}),
  exec: (command = {}, options = {}) =>
    borg.tool("exec", toolArguments(typeof command === "string" ? {cmd: command} : command, options)),
  sh: (command = {}, options = {}) => borg.exec(command, options),
  list: (path = ".", limit = 200) => hostCall("list_files", {path, limit}),
  ls: (path = ".", limit = 200) => hostCall("list_files", {path, limit}),
  read: (path, options = {}) => hostCall("read_file", {path, ...options}),
  search: (pattern, options = {}) => hostCall("search_files", {pattern, ...options}),
  write: (path, content, options = {}) => hostCall("write_file", {overwrite: true, ...options, path, content}),
  edit: (path, oldText, newText, options = {}) =>
    hostCall("edit_file", {path, old_text: oldText, new_text: newText, ...options}),
  image: (...args) => {
    if (args.length === 1 && args[0] && typeof args[0] === "object" && !Array.isArray(args[0])) {
      const {paths, ...rest} = args[0];
      return hostCall("inspect_image", {...rest, ...(paths !== undefined ? {paths: flatPaths([paths])} : {})});
    }
    let options = {};
    if (args.length > 1 && args[args.length - 1] && typeof args[args.length - 1] === "object" && !Array.isArray(args[args.length - 1])) {
      options = args.pop();
    }
    return hostCall("inspect_image", {...options, paths: flatPaths(args)});
  },
  show_code: (code, runtime = "javascript") => borg.tool("show_code", {code, runtime}),
  generate_audio: async (prompt, seconds, out, {seed, resume = false} = {}) => {
    const script = require("node:path").join(__dirname, "borg_sound.py");
    const args = ["-IB", script, "--subscription", "--seconds", String(seconds), "--out", out];
    if (seed != null) args.push("--seed", String(seed));
    if (resume) args.push("--resume");
    const proc = Bun.spawn(["python3", ...args, "--", prompt], {stdin: "ignore", stdout: "pipe", stderr: "pipe"});
    const [code, output, error] = await Promise.all([
      proc.exited, new Response(proc.stdout).text(), new Response(proc.stderr).text(),
    ]);
    if (code !== 0) throw new BorgError(error.trim() || "OpenAI Sound failed");
    return JSON.parse(output);
  },
  preview_html: (html) => hostCall("preview_html", {html}),
  show_html: (html, {snapshot = false} = {}) => snapshot === true ? hostCall("snapshot_html", {html}) : borg.tool("show_html", {html}),
  show_preview: (path, {caption} = {}) => hostCall("show_preview", {path, caption}),
  show_image: (paths, options = {}) => {
    if (paths && typeof paths === "object" && !Array.isArray(paths)) return borg.tool("show_image", paths);
    return borg.tool("show_image", {...options, paths: flatPaths([paths])});
  },
  tools: (query = undefined, limit = 10) =>
    hostCall("capabilities", query === undefined || query === null ? {} : {query, limit}),
  mcp: (name, args = {}) => hostCall("mcp_call", {name, arguments: args ?? {}}),
  mcp_tools: () => hostCall("mcp_tools", {}),
  extensions: () => borg.tool("list_extensions", {}),
  reload_extensions: () => borg.tool("reload_extensions", {}),
  workflows: () => borg.tool("list_workflows", {}),
  run_workflow: (workflow, args = {}) => borg.tool("run_workflow", {workflow: String(workflow), arguments: args ?? {}}),
  ext: (extensionId) => {
    const id = String(extensionId);
    const wire = (tool) => {
      const s = String(tool);
      const p = `ext__${id}__`;
      return s.startsWith(p) ? s : `${p}${s}`;
    };
    const api = {
      call: (tool, args = {}) => borg.tool(wire(tool), args ?? {}),
      workflow: (name, args = {}) => {
        const s = String(name);
        return borg.run_workflow(s.includes(":") ? s : `${id}:${s}`, args ?? {});
      },
    };
    return new Proxy(api, {
      get: (target, prop) => (Object.hasOwn(target, prop) || typeof prop !== "string" || prop === "then"
        ? target[prop]
        : (args = {}) => target.call(prop, args)),
    });
  },
  history: (text = undefined, options = {}) =>
    hostCall("history", {...(text === undefined || text === null ? {} : {text}), ...options}),
  history_index: (afterSequence = undefined, limit = undefined, fields = {}) =>
    hostCall("borg_tool", {
      name: "history_index",
      arguments: typeof afterSequence === "object" && afterSequence !== null
        ? afterSequence
        : {
          ...(afterSequence === undefined || afterSequence === null ? {} : {after_sequence: afterSequence}),
          ...(limit === undefined || limit === null ? {} : {limit}),
          ...fields,
        },
    }),
  runtime_status: () => hostCall("runtime_status", {}),
  checkpoint: (key, state) => { checkpoints[key] = state; return hostCall("runtime_checkpoint", {key, state}); },
  restore: (key = undefined) => key !== undefined && key in checkpoints
    ? Promise.resolve(checkpoints[key])
    : hostCall("runtime_restore", key === undefined ? {} : {key}),
  batch: async (calls, options = {}) => {
    const settled = await Promise.allSettled(calls.map(item => {
      let name, args;
      if (Array.isArray(item)) [name, args] = [item[0], item.length > 1 ? item[1] : {}];
      else if (item && typeof item === "object") [name, args] = [item.operation || item.name, item.arguments];
      else throw new TypeError("each batch entry must be [name, args] or {name, arguments}");
      const [operation, routed] = route(name, args);
      return hostCall(operation, routed);
    }));
    return settled.map(r => {
      if (r.status === "fulfilled") return r.value;
      if (options.return_exceptions || options.returnExceptions) return r.reason;
      throw r.reason;
    });
  },
};
borg.aio = borg;  // every call is already a promise; kept for parity with Python.


const rlm = async (message, options = {}) => {
  const snapshot = await borg.tool("spawn_agent", {
    task_name: options.task_name || `runtime-${crypto.randomUUID().slice(0, 12)}`,
    message: String(message),
    ...(options.provider === undefined ? {} : {provider: options.provider}),
    ...(options.model === undefined ? {} : {model: options.model}),
    ...(options.reasoning_effort === undefined ? {} : {reasoning_effort: options.reasoning_effort}),
  });
  const target = snapshot.task_name || snapshot.session_id;
  return {
    ...snapshot, snapshot,
    followup: m => borg.tool("followup_task", {target, message: m}),
    send: m => borg.tool("send_message", {target, message: m}),
    interrupt: () => borg.tool("interrupt_agent", {target}),
    wait: (timeout_ms) => borg.tool("wait_agent", timeout_ms === undefined ? {} : {timeout_ms}),
  };
};
rlm.list = async (pathPrefix) =>
  (await borg.tool("list_agents", pathPrefix === undefined ? {} : {path_prefix: pathPrefix})).agents || [];
rlm.run = rlm;
borg.rlm = rlm;

// Any other property is a Borg capability: borg.<name>({...}).
const borgProxy = new Proxy(borg, {
  get: (target, name) => (Object.hasOwn(target, name) || typeof name !== "string" || name === "then"
    ? target[name]
    : (args = {}, fields = undefined) => target.tool(name, args, fields)),
});

const cua = new Proxy((op, args = {}) => borg.tool("computer_use", {...args, op}), {
  get: (target, op) => (typeof op !== "string" || op === "then" || op in target
    ? target[op]
    : (args = {}) => target(op, args)),
});

const context = vm.createContext({
  borg: borgProxy, cua, console: runtimeConsole, BorgError, BorgCancelledError,
  setTimeout, clearTimeout, setInterval, clearInterval, queueMicrotask,
  ...(typeof Bun === "undefined" ? {} : {Bun}),
  process, require, Buffer, URL, TextEncoder, TextDecoder, fetch,
});

// Names the worker installs; checkpoints and reset leave them alone.
const BUILTINS = new Set(Object.keys(context));

// --- evaluation -----------------------------------------------------------------

let tsTranspiler = null;

function finalExpressionParts(source) {
  const lines = source.replace(/\r\n/g, "\n").split("\n");
  while (lines.length && lines[lines.length - 1].trim() === "") lines.pop();
  if (!lines.length) return null;
  const last = lines[lines.length - 1].trim().replace(/;$/, "");
  if (!last || /^(const|let|var|function|async\s+function|class|if|for|while|do|try|catch|finally|switch|throw|return|import|export|\}|\/\/)/.test(last)) {
    return null;
  }
  const body = lines.slice(0, -1).join("\n");
  return {body: body && `${body}\n`, expression: last};
}

function compile(source, runtime) {
  if (runtime !== "typescript") return source;
  if (typeof Bun === "undefined" || !Bun.Transpiler) throw new Error("TypeScript needs Bun.Transpiler");
  if (!tsTranspiler) tsTranspiler = new Bun.Transpiler({loader: "ts"});
  // The transpiler drops a bare final expression as unused; keep it observable.
  const parts = finalExpressionParts(source);
  if (parts) {
    try {
      return tsTranspiler.transformSync(`${parts.body};globalThis.__borg_result__ = (${parts.expression});`)
        + "\n__borg_result__";
    } catch (_) { /* fall through */ }
  }
  return tsTranspiler.transformSync(source);
}

// Top-level (column 0) declarations become assignments to the persistent global object, so
// they survive into later cells even when this cell runs inside the async wrapper `await` needs,
// and a later cell may declare the same name again.
function hoistDeclarations(source) {
  return source.split("\n").map(line => {
    let m = /^(?:const|let|var)\s+([A-Za-z_$][\w$]*)(\s*=)/.exec(line);
    if (m) return `${m[1]}${m[2]}${line.slice(m[0].length)}`;
    m = /^(?:const|let|var)\s+([[{].*?[\]}])\s*=(.*)$/.exec(line);
    if (m && !/;\s*\S/.test(m[2])) return `(${m[1]} =${m[2].replace(/;\s*$/, "")});`;
    m = /^((?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)\s*\()/.exec(line);
    if (m) return `${m[2]} = ${line}`;
    m = /^class\s+([A-Za-z_$][\w$]*)\b/.exec(line);
    if (m) return `${m[1]} = ${line}`;
    return line;
  }).join("\n");
}

async function execute(source, runtime) {
  const compiled = hoistDeclarations(compile(source, runtime));
  const parts = finalExpressionParts(compiled);
  const candidates = [compiled];
  if (parts) candidates.push(`(async () => {${parts.body}return (${parts.expression});\n})()`);
  candidates.push(`(async () => {${compiled}\n})()`);
  let script, parseError;
  for (const candidate of candidates) {
    try { script = new vm.Script(candidate, {filename: "<borg-runtime>"}); break; } catch (error) {
      if (!(error instanceof SyntaxError)) throw error;
      parseError = parseError || error;
    }
  }
  if (!script) throw parseError;
  let value = script.runInContext(context);
  if (value && typeof value.then === "function") value = await value;
  return value;
}

function jsonSafe(value) {
  if (value === undefined) return null;
  try {
    const text = JSON.stringify(value);
    return text === undefined ? String(value) : JSON.parse(text);
  } catch (_) {
    return formatValue(value);
  }
}

function formatError(error) {
  if (error instanceof BorgError || (error && error.name === "BorgError")) return `BorgError: ${error.message}`;
  const stack = error && typeof error.stack === "string" ? error.stack : String(error);
  let lines = stack.split("\n");
  // Bun prefixes the throwing source line and a caret; drop that excerpt.
  if (/<borg-runtime>:\d+$/.test(lines[0]) && lines.indexOf("") > 0) lines = lines.slice(lines.indexOf("") + 1);
  lines = lines.filter(line => !/^\s+at .*(borg_worker_bun|\((unknown|native)|node:|internal)/.test(line));
  const text = lines.join("\n");
  return error && error.message && !text.includes(error.message) ? `${error.name}: ${error.message}\n${text}` : text;
}

// Keep late timers from publishing into the next evaluation.
const cellImages = new (require("node:async_hooks").AsyncLocalStorage)();
function showImage(data, caption = "") {
  const cell = current;
  if (!cell || cellImages.getStore() !== cell.id) throw new Error("show_image requires a running user cell");
  if (!require("node:util").types.isUint8Array(data)) throw new TypeError("show_image expects PNG bytes, not a path");
  if (typeof caption !== "string" || Buffer.byteLength(caption) > 512)
    throw new Error("image caption must be a string up to 512 UTF-8 bytes");
  if (cell.images.length >= 4 || data.byteLength + cell.imageBytes > 4 * 1024 * 1024)
    throw new Error("cell images exceed 4 images or 4 MiB");
  cell.images.push({data: Buffer.from(data).toString("base64"), caption});
  cell.imageBytes += data.byteLength;
}

async function cmdEval(message) {
  const id = message.id;
  const runtime = message.runtime === "typescript" ? "typescript" : "javascript";
  const started = Date.now();
  executionCount += 1;
  let cancel;
  const cancelled = new Promise((_, reject) => { cancel = reason => reject(new BorgCancelledError(reason)); });
  current = {id, out: new Capture("stdout", id), err: new Capture("stderr", id), cancel};
  let body;
  try {
    if (message.user_cell) {
      context.show_image = showImage;
      current.images = [];
      current.imageBytes = 0;
    }
    const run = () => execute(message.code || "", runtime);
    const value = await Promise.race([message.user_cell ? cellImages.run(current.id, run) : run(), cancelled]);
    body = {ok: true, value: jsonSafe(value)};
  } catch (error) {
    const isCancel = error instanceof BorgCancelledError;
    body = {ok: false, error_type: isCancel ? "cancelled" : (error && error.name) || "Error",
      error: formatError(error), ...(isCancel ? {cancelled: true} : {})};
  }
  const cell = current;
  if (message.user_cell) {
    delete context.show_image;
    if (body.ok && cell.images.length) body.cell_images = cell.images;
  }
  current = null;
  for (const [callId, waiter] of pending) {
    pending.delete(callId);
    waiter.reject(new BorgCancelledError("cell finished"));
  }
  return {...body, stdout: cell.out.result(), stderr: cell.err.result(),
    stdout_truncated: cell.out.dropped > 0, stderr_truncated: cell.err.dropped > 0,
    duration_ms: Date.now() - started};
}

function jsonExact(value) {
  try { return JSON.stringify(JSON.parse(JSON.stringify(value))) === JSON.stringify(value) && JSON.stringify(value) !== undefined; }
  catch (_) { return false; }
}

function cmdCheckpoint() {
  const json = {}, saved = [], skipped = [];
  for (const name of Object.keys(context)) {
    if (name.startsWith("_") || BUILTINS.has(name)) continue;
    const value = context[name];
    if (typeof value === "function" || !jsonExact(value)) { skipped.push({name, reason: "not JSON"}); continue; }
    json[name] = value;
    saved.push(name);
  }
  return {ok: true, state: {version: 1, runtime: "javascript", json, checkpoints: {...checkpoints},
    execution_count: executionCount}, saved: saved.sort(), skipped};
}

function cmdRestore(message) {
  const state = message.state;
  if (!state || typeof state !== "object" || state.version !== 1) {
    return {ok: false, error: "restore needs a version 1 checkpoint state object"};
  }
  const restored = [], skipped = [];
  for (const [name, value] of Object.entries(state.json || {})) {
    if (/^[A-Za-z$][A-Za-z0-9_$]*$/.test(name) && !BUILTINS.has(name)) { context[name] = value; restored.push(name); }
    else skipped.push({name, reason: "not a public identifier"});
  }
  Object.assign(checkpoints, state.checkpoints || {});
  executionCount = Math.max(executionCount, Number(state.execution_count) || 0);
  return {ok: true, restored: restored.sort(), skipped};
}

function stats() {
  return {pid: process.pid, rss_bytes: rssBytes(), execution_count: executionCount, busy: current !== null,
    uptime_ms: Date.now() - STARTED, runtime: "javascript", bun: typeof Bun === "undefined" ? null : Bun.version};
}

function respond(message, body) {
  writeFrame({type: "result", id: message.id, command: message.type, ...body,
    rss_bytes: rssBytes(), execution_count: executionCount});
}

// --- control loop ---------------------------------------------------------------

const queue = [];
let running = false;

async function drain() {
  if (running) return;
  running = true;
  while (queue.length) {
    const message = queue.shift();
    let body;
    try {
      if (message.type === "eval") body = await cmdEval(message);
      else if (message.type === "checkpoint") body = cmdCheckpoint();
      else if (message.type === "restore") body = cmdRestore(message);
      else if (message.type === "reset") {
        for (const name of Object.keys(context)) if (!BUILTINS.has(name)) delete context[name];
        for (const key of Object.keys(checkpoints)) delete checkpoints[key];
        body = {ok: true};
      } else if (message.type === "shutdown") {
        respond(message, {ok: true});
        process.exit(0);
      } else body = {ok: false, error: `unknown command ${JSON.stringify(message.type)}`};
    } catch (error) {
      body = {ok: false, error_type: (error && error.name) || "Error", error: formatError(error)};
    }
    respond(message, body);
  }
  running = false;
}

function handle(message) {
  switch (message.type) {
    case "host_result": {
      const waiter = pending.get(message.id);
      if (!waiter) return;
      pending.delete(message.id);
      if (message.ok) waiter.resolve(message.result);
      else waiter.reject(new BorgError(message.error || "Borg host call failed"));
      return;
    }
    case "ping": respond(message, {ok: true, pong: true}); return;
    case "stats": respond(message, {ok: true, ...stats()}); return;
    case "cancel":
      if (current && (message.target == null || message.target === current.id)) current.cancel("cancelled by host");
      return;
    default:
      queue.push(message);
      drain();
  }
}

let inbound = Buffer.alloc(0);
process.stdin.on("data", chunk => {
  inbound = inbound.length ? Buffer.concat([inbound, chunk]) : Buffer.from(chunk);
  while (inbound.length >= 4) {
    const length = inbound.readUInt32BE(0);
    if (length > MAX_FRAME) { fs.writeSync(2, "borg_worker_bun: oversized frame\n"); process.exit(2); }
    if (inbound.length < 4 + length) break;
    const body = inbound.subarray(4, 4 + length).toString("utf8");
    inbound = inbound.subarray(4 + length);
    let message;
    try { message = JSON.parse(body); } catch (_) { fs.writeSync(2, "borg_worker_bun: bad frame\n"); process.exit(2); }
    if (!message || typeof message !== "object" || Array.isArray(message)) process.exit(2);
    handle(message);
  }
});
process.stdin.on("end", () => process.exit(0));
process.on("unhandledRejection", () => {});
// User writes to process.stdout/stderr land in the cell's output, never in the control stream.
for (const [stream, name] of [[process.stdout, "stdout"], [process.stderr, "stderr"]]) {
  stream.write = (chunk, encoding, callback) => {
    const text = typeof chunk === "string" ? chunk : Buffer.from(chunk).toString("utf8");
    if (current) (name === "stdout" ? current.out : current.err).write(text);
    else if (name === "stderr") fs.writeSync(2, text);
    if (typeof encoding === "function") encoding(); else if (typeof callback === "function") callback();
    return true;
  };
}

writeFrame({type: "hello", pid: process.pid, protocol: 1, runtime: "javascript",
  python: `bun ${typeof Bun === "undefined" ? "?" : Bun.version}`, rss_bytes: rssBytes(), execution_count: 0});
