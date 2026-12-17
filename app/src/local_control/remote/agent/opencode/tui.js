// Written by Varp. A plugin for OpenCode's terminal: it tells Varp on this Mac
// what OpenCode is doing, so that your phone can show it as a conversation,
// and takes what you answer or send there.
//
// It writes into ~/.varp/agents/live and listens on a socket in that folder.
// Both are only open to your own account. Nothing leaves this Mac through it.
// To take it away, use Varp's settings, or delete this folder.

import fs from "node:fs"
import net from "node:net"
import os from "node:os"
import path from "node:path"

const LOOK_EVERY = 250
// Something may change without an event: everything is looked at this often.
const LOOK_ANYWAY = 2000
const TAKEN_WITHIN = 5000
const MOST_MODELS = 40
// The terminal holds only the end of a long conversation; the plugin asks for
// the part before it, up to this many messages.
const PAGE = 100
const MOST_MESSAGES = 2000
const MOST_DETAILS = 300

const list = (value) => (Array.isArray(value) ? value : [])
const string = (value) => (typeof value === "string" ? value : "")
const record = (value) => (value && typeof value === "object" && !Array.isArray(value) ? value : {})
const capital = (word) => word.charAt(0).toUpperCase() + word.slice(1)
const pause = (ms) => new Promise((done) => setTimeout(done, ms))

class Refused extends Error {
  constructor(code, message) {
    super(message)
    this.code = code
  }
}

const moved = () => new Refused("stale", "OpenCode has moved on")

// ---- The conversation ------------------------------------------------------

const TOOL_NAMES = { webfetch: "Web Fetch", websearch: "Web Search", todowrite: "Todos", bash: "Shell", lsp: "LSP" }

function toolName(name) {
  return TOOL_NAMES[name] ?? name.split(/[_-]/).filter(Boolean).map(capital).join(" ")
}

function toolLabel(value) {
  const input = record(value)
  for (const key of ["description", "command", "path", "filePath", "pattern", "url", "query", "name"]) {
    if (string(input[key])) return input[key]
  }
  const asked = string(record(list(input.questions)[0]).question)
  return asked || (Object.values(input).find((field) => string(field)) ?? "")
}

/** The items of a message, as far as they are finished, and whether all are. */
export function itemsOf(message, running) {
  const at = message.time?.created ? new Date(message.time.created).toISOString() : undefined
  const note = (text) => ({ done: true, items: [{ t: "note", id: message.id, text, at }] })
  switch (message.type) {
    case "user":
      return {
        done: true,
        items: [{ t: "user", id: message.id, text: string(message.text), images: list(message.files).length, at }],
      }
    case "skill":
      return {
        done: true,
        items: [
          { t: "tool", id: message.id, name: "Skill", label: string(message.name) },
          { t: "done", id: message.id, error: false },
        ],
      }
    case "shell": {
      const items = [{ t: "tool", id: message.id, name: "Shell", label: string(message.command) }]
      const done = message.time?.completed !== undefined || message.status !== "running"
      if (done) items.push({ t: "done", id: message.id, error: (message.exit ?? 0) !== 0 })
      return { done, items }
    }
    case "compaction":
      if (message.status === "running") return { done: false, items: [] }
      return note(
        message.status === "completed" ? "Earlier conversation summarized" : "The conversation could not be summarized",
      )
    case "idle":
      if (message.outcome === "interrupted") return note("Interrupted")
      if (message.outcome === "failed") return note(string(message.error?.message) || "Stopped by an error")
      return { done: true, items: [] }
    case "assistant":
      break
    default:
      return { done: true, items: [] }
  }
  // What is not running any more gets no end of its own when it was cut off.
  const over = message.time?.completed !== undefined || message.error !== undefined || !running
  const content = list(message.content)
  const items = []
  let done = over
  content.forEach((part, index) => {
    const finished = over || index < content.length - 1
    if (part.type === "text") {
      if (!finished) done = false
      else if (string(part.text).trim()) items.push({ t: "text", id: `${message.id}:${index}`, text: part.text, at })
    } else if (part.type === "tool") {
      const status = part.state?.status
      if (status === "streaming" && !over) {
        done = false
        return
      }
      const id = `${message.id}:${part.id}`
      items.push({ t: "tool", id, name: toolName(string(part.name)), label: toolLabel(part.state?.input) })
      if (status === "completed" || status === "error" || !running) {
        items.push({ t: "done", id, error: status !== "completed" })
      } else done = false
    }
  })
  return { done, items }
}

/** Writes a conversation down as it grows; what is taken back is said too. */
export class Conversation {
  constructor(file) {
    this.file = file
    // The messages that were written, in order: their id, what was written of
    // them, and the last item a client can go back to.
    this.written = []
    this.rewinds = 0
    fs.writeFileSync(file, "", { mode: 0o600 })
  }

  update(messages, revert, running) {
    // Not read yet, or let go of for a moment.
    if (messages.length === 0) return
    const cut = revert ? messages.findIndex((message) => message.id === revert) : -1
    const shown = cut < 0 ? messages : messages.slice(0, cut)
    const at = new Map(shown.map((message, index) => [message.id, index]))
    const lines = []

    let kept = this.written.length
    while (kept > 0 && !at.has(this.written[kept - 1].id)) kept--
    const gone = this.written.splice(kept)
    if (gone.some((entry) => entry.last)) {
      const after = this.written.findLast((entry) => entry.last)?.last ?? null
      lines.push({ t: "rewind", id: `rewind-${++this.rewinds}`, after })
    }

    const known = new Map(this.written.map((entry) => [entry.id, entry]))
    // What is before the first message that was written is older: a page that
    // was loaded later.
    const first = shown.findIndex((message) => known.has(message.id))
    const newest = shown.findLastIndex((message) => message.type === "assistant")
    shown.forEach((message, index) => {
      let entry = known.get(message.id)
      if (entry ? entry.done : index < first) return
      if (!entry) {
        entry = { id: message.id, items: new Set(), last: undefined, done: false }
        this.written.push(entry)
      }
      const { done, items } = itemsOf(message, running && index >= newest)
      for (const item of items) {
        const key = `${item.t}:${item.id}`
        if (entry.items.has(key)) continue
        entry.items.add(key)
        if (item.t !== "done") entry.last = item.id
        lines.push(item)
      }
      entry.done = done
    })
    if (lines.length) fs.appendFileSync(this.file, lines.map((line) => JSON.stringify(line) + "\n").join(""))
  }
}

// ---- What it asks ----------------------------------------------------------

function diffLines(metadata) {
  const first = record(list(metadata.files)[0])
  const diff = string(first.patch) || string(first.diff) || string(metadata.diff)
  return diff.split("\n").filter((line) => !/^(Index:|=+$|---|\+\+\+|diff |index )/.test(line))
}

/** The question for a permission, in the words of OpenCode's own page. */
export function permissionQuestion(request, tool, format) {
  const input = record(tool?.input)
  const metadata = { ...record(tool?.metadata), ...record(request.metadata) }
  const resources = list(request.resources).filter(string)
  const file = string(input.path) || string(input.filePath) || resources[0] || ""
  let title = `Use ${toolName(request.action)}`
  let details = resources
  switch (request.action) {
    case "shell":
    case "bash":
      title = "Shell command"
      details = string(input.command) ? input.command.split("\n") : resources
      if (string(input.description)) details = [...details, input.description]
      break
    case "edit":
    case "write":
    case "apply_patch":
      title = `Edit ${format(file)}`
      details = diffLines(metadata)
      break
    case "read":
    case "list":
      title = `${capital(request.action)} ${format(file)}`
      details = []
      break
    case "webfetch":
      title = "Web Fetch"
      details = [string(input.url) || string(metadata.url) || resources[0] || ""]
      break
    case "external_directory":
      title = "Access a folder outside the project"
      details = resources.map(format)
      break
    case "doom_loop":
      title = "Continue after repeated failures"
      details = []
      break
  }
  const save = list(request.save).filter(string)
  const always = save.length === 1 && save[0] !== "*" ? `Always allow ${save[0]}` : "Always allow"
  return {
    id: request.id,
    title,
    details: [...(string(request.message) ? [request.message] : []), ...details].slice(0, MOST_DETAILS),
    text: "Do you want to allow this?",
    choices: [
      { id: 1, text: "Allow once", kind: "yes" },
      ...(save.length ? [{ id: 2, text: always, kind: "other" }] : []),
      { id: 3, text: "Reject", kind: "no" },
    ],
  }
}

/** The fields of a form that count, with what was answered so far. */
function activeFields(form, answers) {
  return list(form.fields).filter((field) =>
    list(field.when).every((when) => {
      const value = answers[when.key]
      if (value === undefined) return false
      const hit = Array.isArray(value) ? value.includes(when.value) : value === when.value
      return when.op === "eq" ? hit : !hit
    }),
  )
}

/** The next field of a form as a question; none when only the terminal can fill it in. */
export function formQuestion(form, answers) {
  const fields = activeFields(form, answers)
  const simple = (field) => !field.hidden && (field.type === "boolean" || (field.type === "string" && list(field.options).length))
  if (!fields.every(simple)) return undefined
  const field = fields.find((field) => answers[field.key] === undefined)
  if (!field) return undefined
  const title = string(form.title)
  const text = string(field.description) || string(field.title) || title
  const choices =
    field.type === "boolean"
      ? [
          { id: 1, text: "Yes", kind: "yes", value: true },
          { id: 2, text: "No", kind: "no", value: false },
        ]
      : field.options.map((option, index) => ({
          id: index + 1,
          text: string(option.description) ? `${option.label}: ${option.description}` : option.label,
          kind: "other",
          value: option.value,
        }))
  return { id: `${form.id}:${field.key}`, title: title === text ? "" : title, details: [], text, choices, key: field.key }
}

// ---- OpenCode --------------------------------------------------------------

export class Reporter {
  constructor(context, folder, pid = process.pid) {
    this.context = context
    this.folder = folder
    this.pid = pid
    this.name = `opencode-${pid}`
    this.file = path.join(folder, `${this.name}.json`)
    this.socket = path.join(folder, `${this.name}.sock`)
    this.shown = undefined
    this.conversations = 0
    this.conversation = undefined
    this.before = ""
    this.answers = new Map()
    this.changed = true
    this.looked = 0
  }

  start() {
    // Left by a process that had this number before.
    this.clear()
    this.server = net.createServer((stream) => this.serve(stream))
    this.server.on("error", () => {})
    this.server.listen(this.socket, () => {
      fs.chmodSync(this.socket, 0o600)
      this.changed = true
    })
    this.server.unref?.()
    this.stopListening = this.context.data.listen(() => (this.changed = true))
    this.timer = setInterval(() => this.look(), LOOK_EVERY)
    this.timer.unref?.()
    this.leave = () => this.clear()
    process.on("exit", this.leave)
    this.look()
  }

  stop() {
    clearInterval(this.timer)
    this.stopListening?.()
    this.server?.close()
    process.off("exit", this.leave)
    this.clear()
  }

  clear() {
    let files = []
    try {
      files = fs.readdirSync(this.folder)
    } catch {}
    for (const file of files) {
      if (file.startsWith(`${this.name}.`) || file.startsWith(`${this.name}-`) || file === `.${this.name}`) {
        fs.rmSync(path.join(this.folder, file), { force: true })
      }
    }
  }

  /** The conversation on screen. */
  sessionID() {
    const route = this.context.ui.router.current()
    return route.type === "session" ? route.sessionID : undefined
  }

  look() {
    const sessionID = this.sessionID()
    const now = Date.now()
    if (!this.changed && sessionID === this.shown && now - this.looked < LOOK_ANYWAY) return
    this.changed = false
    this.looked = now
    try {
      this.report(sessionID)
    } catch (error) {
      // The folder is gone, or a field is not what it was: the terminal must
      // not notice, and the next look tries again.
      this.failed = error
    }
  }

  report(sessionID) {
    const { data } = this.context
    if (!this.conversation || sessionID !== this.shown) {
      const old = this.conversation?.file
      this.conversation = new Conversation(path.join(this.folder, `${this.name}-${++this.conversations}.jsonl`))
      this.shown = sessionID
      this.older = undefined
      if (old) fs.rmSync(old, { force: true })
      if (sessionID) this.fetch(sessionID, this.conversation)
    }
    const session = sessionID && data.session.get(sessionID)
    // Written once the part before is known: a file only grows at its end.
    if (sessionID && this.older) {
      let messages = list(data.session.message.list(sessionID))
      if (this.conversation.written.length === 0 && messages.length) {
        const first = this.older.findIndex((message) => message.id === messages[0].id)
        messages = [...this.older.slice(0, Math.max(first, 0)), ...messages]
        this.older = []
      }
      this.conversation.update(messages, session?.revert?.messageID, data.session.status(sessionID) === "running")
    }
    const text = JSON.stringify(this.said(sessionID, session))
    if (text === this.before && fs.existsSync(this.file)) return
    const half = path.join(this.folder, `.${this.name}`)
    fs.writeFileSync(half, text, { mode: 0o600 })
    fs.renameSync(half, this.file)
    this.before = text
  }

  /** The conversation from the server, which has all of it. */
  async fetch(sessionID, conversation) {
    const found = []
    try {
      let cursor
      while (found.length < MOST_MESSAGES) {
        const from = cursor ? { cursor } : { order: "desc" }
        const page = await this.context.client.message.list({ sessionID, limit: PAGE, ...from })
        found.push(...list(page.data))
        cursor = page.cursor?.next
        if (!cursor || list(page.data).length < PAGE) break
      }
    } catch {
      // Then it begins where the terminal's own part does.
    }
    if (this.conversation !== conversation) return
    this.older = found.reverse()
    this.changed = true
    this.look()
  }

  said(sessionID, session) {
    const { data, ui } = this.context
    const location = session?.location ?? this.context.location ?? data.location.default()
    const said = {
      v: 1,
      pid: this.pid,
      agent: { id: "opencode", name: "OpenCode" },
      session: { id: sessionID ?? `new-${this.pid}`, name: string(session?.title), cwd: string(location?.directory) },
      chat: path.basename(this.conversation.file),
      socket: path.basename(this.socket),
    }
    const models = list(data.location.model.list(location)).filter((model) => model.enabled !== false)
    const current = ui.model.current()
    const info = current && models.find((m) => m.providerID === current.providerID && m.id === current.modelID)
    if (current) {
      said.model = { id: `${current.providerID}/${current.modelID}`, name: info?.name ?? current.modelID }
      if (current.variant) said.effort = current.variant
    }
    if (!sessionID) {
      // There is nothing yet to send to: the first message is typed.
      return { ...said, state: { is: "idle" }, can: ["message", "commands"] }
    }
    const running = data.session.status(sessionID) === "running"
    const asked = this.asked(sessionID)
    said.state = {
      is: asked.any ? "asking" : running ? "working" : "idle",
      since: running ? session?.time?.busy : (session?.time?.idle ?? session?.time?.updated),
    }
    if (asked.question) {
      const { choices, key, ...question } = asked.question
      said.question = { ...question, choices: choices.map(({ value, ...choice }) => choice) }
    }
    const usage = this.usage(sessionID, session, models)
    if (usage) {
      said.tokens = usage.tokens
      // As OpenCode counts it in its own sidebar.
      if (usage.size) said.meters = [{ id: "context", label: "Context", used: usage.tokens, size: usage.size }]
    }
    said.choices = this.choices(models, current)
    said.can = ["message", "commands", "say", "interrupt"]
    if (said.choices.models.length) said.can.push("model")
    if (said.choices.efforts.length) said.can.push("effort")
    return said
  }

  usage(sessionID, session, models) {
    const messages = this.context.data.session.message.list(sessionID) ?? []
    const cut = messages.findIndex((message) => message.id === session?.revert?.messageID)
    const last = (cut < 0 ? messages : messages.slice(0, cut)).findLast(
      (message) => message.type === "assistant" && (message.tokens?.output ?? 0) > 0,
    )
    if (!last) return undefined
    const { input, output, reasoning, cache } = last.tokens
    const tokens = input + output + reasoning + cache.read + cache.write
    const model = models.find((m) => m.providerID === last.model.providerID && m.id === last.model.id)
    return { tokens, size: model?.limit?.context }
  }

  choices(models, current) {
    let offered = models
    if (offered.length > MOST_MODELS) {
      // A provider like OpenRouter has thousands: the newest of the one in use.
      offered = offered
        .filter((model) => model.providerID === current?.providerID)
        .sort((a, b) => (b.time?.released ?? 0) - (a.time?.released ?? 0))
      const used = offered.findIndex((model) => model.id === current?.modelID)
      offered = [...(used >= MOST_MODELS ? [offered[used]] : []), ...offered].slice(0, MOST_MODELS)
    }
    const variants = list(this.context.ui.model.variant.list())
    return {
      models: offered.map((model) => ({ id: `${model.providerID}/${model.id}`, name: model.name })),
      efforts: variants.length
        ? [{ id: "default", name: "Default" }, ...variants.map((id) => ({ id, name: capital(id) }))]
        : [],
    }
  }

  /** What it waits for, also in an agent this conversation started. */
  asked(sessionID) {
    const { data, ui } = this.context
    const family = [...new Set([sessionID, ...list(data.session.family(sessionID))])]
    for (const id of family) {
      const request = list(data.session.permission.list(id))[0]
      if (request) {
        const tool = this.tool(request)
        return { any: true, request, question: permissionQuestion(request, tool, (file) => ui.format.path(file)) }
      }
    }
    for (const id of family) {
      const form = list(data.session.form.list(id))[0]
      if (form) return { any: true, form, question: formQuestion(form, this.answers.get(form.id) ?? {}) }
    }
    this.answers.clear()
    return { any: false }
  }

  tool(request) {
    if (request.source?.type !== "tool") return undefined
    const message = this.context.data.session.message.get(request.sessionID, request.source.messageID)
    const part = list(message?.content).find((part) => part.type === "tool" && part.id === request.source.id)
    return part?.state?.status === "streaming" ? undefined : part?.state
  }

  // ---- Requests ----

  serve(stream) {
    let text = ""
    stream.setEncoding("utf8")
    stream.on("error", () => {})
    stream.on("data", (part) => {
      if (text.includes("\n")) return
      text += part
      if (!text.includes("\n")) return
      this.take(text.slice(0, text.indexOf("\n"))).then((answer) => stream.end(JSON.stringify(answer) + "\n"))
    })
  }

  async take(line) {
    try {
      await this.run(JSON.parse(line))
      this.changed = true
      this.look()
      return {}
    } catch (error) {
      const code = error instanceof Refused ? error.code : error instanceof SyntaxError ? "bad_request" : "unavailable"
      return { error: { code, message: string(error?.message) || "OpenCode did not do it" } }
    }
  }

  async until(look) {
    const end = Date.now() + TAKEN_WITHIN
    while (!look()) {
      if (Date.now() > end) throw new Refused("unavailable", "OpenCode did not take it")
      await pause(30)
    }
  }

  async run(request) {
    const { client, data, ui } = this.context
    const sessionID = this.sessionID()
    if (!sessionID || (request.session !== undefined && request.session !== sessionID)) throw moved()
    const current = ui.model.current()
    switch (request.do) {
      case "say": {
        if (!string(request.text).trim()) throw new Refused("bad_request", "text: a text is needed")
        // The model that stands in the terminal counts, as when it is typed there.
        const set = data.session.get(sessionID)?.model
        if (current && set && !sameModel(current, set)) await this.setModel(sessionID, current)
        await client.session.prompt({ sessionID, text: request.text })
        return
      }
      case "interrupt":
        await client.session.interrupt({ sessionID })
        return
      case "model": {
        const at = string(request.id).indexOf("/")
        if (at < 1) throw new Refused("bad_request", "id: provider/model")
        await this.setModel(sessionID, { providerID: request.id.slice(0, at), modelID: request.id.slice(at + 1) })
        return
      }
      case "effort": {
        if (!current) throw new Refused("unavailable", "no model is selected")
        const variant = request.id === "default" ? undefined : request.id
        if (variant !== undefined && !list(ui.model.variant.list()).includes(variant))
          throw new Refused("bad_request", "id: not an effort of this model")
        await this.setModel(sessionID, { ...current, variant })
        return
      }
      case "answer":
        await this.answer(sessionID, request)
        return
      default:
        throw new Refused("bad_request", `do: ${request.do} is not known`)
    }
  }

  async setModel(sessionID, { providerID, modelID, variant }) {
    const model = { providerID, id: modelID, ...(variant ? { variant } : {}) }
    await this.context.client.session.switchModel({ sessionID, model })
    await this.until(() => {
      const set = this.context.data.session.get(sessionID)?.model
      return set && sameModel({ providerID, modelID, variant }, set)
    })
  }

  async answer(sessionID, { question, choice }) {
    const { client, data } = this.context
    const asked = this.asked(sessionID)
    if (asked.question?.id !== question) throw moved()
    const chosen = asked.question.choices.find((known) => known.id === choice)
    if (!chosen) throw new Refused("bad_request", "choice: not offered")
    if (asked.request) {
      const { id, sessionID: owner } = asked.request
      const decision = { 1: "once", 2: "always", 3: "reject" }[choice]
      await client.permission.reply({ sessionID: owner, requestID: id, decision })
      await this.until(() => !list(data.session.permission.list(owner)).some((open) => open.id === id))
      return
    }
    const { form } = asked
    const answer = { ...this.answers.get(form.id), [asked.question.key]: chosen.value }
    const left = activeFields(form, answer).some((field) => answer[field.key] === undefined)
    if (left) {
      this.answers.set(form.id, answer)
      return
    }
    await data.session.form.reply({ sessionID: form.sessionID, formID: form.id, answer }, form.location)
    await this.until(() => !list(data.session.form.list(form.sessionID)).some((open) => open.id === form.id))
  }
}

function sameModel(selected, set) {
  const variant = (value) => (value === "default" ? undefined : value) ?? undefined
  return (
    selected.providerID === set.providerID &&
    selected.modelID === set.id &&
    variant(selected.variant) === variant(set.variant)
  )
}

export default {
  id: "varp.report",
  setup(context) {
    const folder = path.join(os.homedir(), ".varp", "agents", "live")
    // Varp makes it. Without it nobody would read.
    if (!fs.existsSync(folder)) return undefined
    const reporter = new Reporter(context, folder)
    reporter.start()
    return () => reporter.stop()
  },
}
