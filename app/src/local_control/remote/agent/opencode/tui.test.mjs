// node --test app/src/local_control/remote/agent/opencode/tui.test.mjs
// The plugin against an OpenCode made of plain objects, in the shapes of 2.6.1.

import assert from "node:assert/strict"
import fs from "node:fs"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { test } from "node:test"

// The same file with a name by which Node knows that it is a module.
const copy = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "varp-oc-")), "tui.mjs")
fs.copyFileSync(new URL("./tui.js", import.meta.url), copy)
const { Conversation, Reporter, formQuestion, itemsOf, permissionQuestion } = await import(copy)

const time = { created: Date.UTC(2026, 11, 17) }
const user = (id, text) => ({ id, type: "user", text, time })
const assistant = (id, content, completed) => ({
  id, type: "assistant", content, model: { providerID: "p", id: "m1" }, time: { ...time, completed },
})
const lines = (file) => fs.readFileSync(file, "utf8").split("\n").filter(Boolean).map((line) => JSON.parse(line))
const brief = (file) => lines(file).map((l) => [l.t, l.id, l.text ?? l.label ?? l.after ?? l.error])

test("a conversation is written down as it grows, and taken back", () => {
  const file = path.join(path.dirname(copy), "c.jsonl")
  const talk = new Conversation(file)
  const one = user("msg_1", "Hi")
  const shell = { type: "tool", id: "t1", name: "shell", state: { status: "running", input: { command: "ls" } } }
  talk.update([one, assistant("msg_2", [{ type: "text", text: "I lo" }])], undefined, true)
  assert.deepEqual(brief(file), [["user", "msg_1", "Hi"]])
  talk.update([one, assistant("msg_2", [{ type: "text", text: "I look." }, shell])], undefined, true)
  assert.deepEqual(brief(file).slice(1), [["text", "msg_2:0", "I look."], ["tool", "msg_2:t1", "ls"]])
  const ended = { ...shell, state: { status: "completed", input: { command: "ls" } } }
  const two = assistant("msg_2", [{ type: "text", text: "I look." }, ended], 5)
  const three = assistant("msg_3", [{ type: "text", text: "One file." }], 6)
  const idle = { id: "msg_4", type: "idle", outcome: "succeeded", time }
  const all = [one, two, three, idle, user("msg_5", "More")]
  talk.update(all, undefined, true)
  talk.update(all, undefined, true)
  assert.deepEqual(brief(file).slice(3), [["done", "msg_2:t1", false], ["text", "msg_3:0", "One file."], ["user", "msg_5", "More"]])
  // An older page is loaded: not new. The list is let go of: nothing is gone.
  talk.update([user("msg_0", "Old"), ...all], undefined, false)
  talk.update([], undefined, false)
  assert.equal(lines(file).length, 6)
  // Back to before the second message, and forward again.
  talk.update(all, "msg_5", false)
  talk.update(all, undefined, false)
  // Taken back for good and written anew.
  talk.update([one, two, user("msg_6", "Other")], undefined, false)
  assert.deepEqual(brief(file).slice(6), [
    ["rewind", "rewind-1", "msg_3:0"], ["user", "msg_5", "More"],
    ["rewind", "rewind-2", "msg_2:t1"], ["user", "msg_6", "Other"],
  ])
})

test("what was cut off has an end", () => {
  const file = path.join(path.dirname(copy), "d.jsonl")
  const running = { type: "tool", id: "t", name: "read", state: { status: "running", input: { path: "/a" } } }
  new Conversation(file).update(
    [assistant("msg_1", [running, { type: "text", text: "Half" }]), { id: "msg_2", type: "idle", outcome: "interrupted", time }],
    undefined, false,
  )
  assert.deepEqual(brief(file), [
    ["tool", "msg_1:t", "/a"], ["done", "msg_1:t", true], ["text", "msg_1:1", "Half"], ["note", "msg_2", "Interrupted"],
  ])
})

test("a step says what it is about", () => {
  const label = (name, input) => {
    const part = { type: "tool", id: "t", name, state: { status: "completed", input } }
    const { items } = itemsOf(assistant("msg_1", [part], 5), false)
    return [items[0].name, items[0].label]
  }
  assert.deepEqual(label("shell", { command: "ls", description: "List" }), ["Shell", "List"])
  assert.deepEqual(label("question", { questions: [{ question: "Which one?" }] }), ["Question", "Which one?"])
  assert.deepEqual(label("todo_list", {}), ["Todo List", ""])
})

test("questions", () => {
  const format = (file) => file.replace("/shop/", "")
  const edit = permissionQuestion(
    { id: "per_1", action: "edit", resources: ["/shop/a.ts"], save: ["*"], metadata: { files: [{ patch: "--- a\n+++ b\n@@ -1 +1 @@\n-x\n+y" }] } },
    { input: { path: "/shop/a.ts" } }, format,
  )
  assert.equal(edit.title, "Edit a.ts")
  assert.deepEqual(edit.details, ["@@ -1 +1 @@", "-x", "+y"])
  assert.deepEqual(edit.choices.map((c) => c.text), ["Allow once", "Always allow", "Reject"])
  const form = {
    id: "frm_1", title: "Which one?",
    fields: [
      { key: "kind", type: "string", title: "Kind", options: [{ value: "a", label: "A", description: "the first" }, { value: "b", label: "B" }] },
      { key: "sure", type: "boolean", title: "Sure?", when: [{ key: "kind", op: "eq", value: "b" }] },
    ],
  }
  assert.deepEqual(formQuestion(form, {}).choices.map((c) => c.text), ["A: the first", "B"])
  assert.equal(formQuestion(form, { kind: "b" }).id, "frm_1:sure")
  assert.equal(formQuestion(form, { kind: "a" }), undefined)
  // Something to write: only the terminal can do that.
  assert.equal(formQuestion({ ...form, fields: [...form.fields, { key: "x", type: "string" }] }, {}), undefined)
})

function openCode(folder) {
  const told = []
  const state = {
    route: { type: "home" }, status: "idle", messages: [], older: [], permissions: [], forms: [],
    current: { providerID: "p", modelID: "m1", variant: undefined },
    session: { id: "ses_1", title: "Shop", location: { directory: "/shop" }, model: { providerID: "p", id: "m1" }, time: { updated: 9 } },
  }
  const models = [
    { providerID: "p", id: "m1", name: "One", enabled: true, limit: { context: 1000 }, variants: [{ id: "high" }] },
    { providerID: "q", id: "x/y", name: "Two", enabled: true, limit: { context: 1000 }, variants: [] },
    { providerID: "q", id: "off", name: "Off", enabled: false, limit: { context: 1000 }, variants: [] },
  ]
  const say = (name) => async (input) => void told.push([name, input])
  const context = {
    location: { directory: "/shop" },
    data: {
      listen: () => () => {},
      location: { default: () => ({ directory: "/shop" }), model: { list: () => models } },
      session: {
        get: (id) => (id === "ses_1" ? state.session : undefined),
        family: () => ["ses_1", "ses_2"], status: () => state.status,
        message: { list: () => state.messages, get: (_, id) => state.messages.find((m) => m.id === id) },
        permission: { list: (id) => state.permissions.filter((p) => p.sessionID === id) },
        form: {
          list: (id) => state.forms.filter((f) => f.sessionID === id),
          reply: async (input) => { told.push(["form", input]); state.forms = [] },
        },
      },
    },
    client: {
      message: {
        // Newest first, a page at a time, as the server has them.
        list: async ({ limit, order, cursor }) => {
          assert.ok(order === "desc" ? !cursor : cursor && !order)
          const all = [...state.older, ...state.messages].reverse()
          const from = cursor ? all.findIndex((m) => m.id === cursor) + 1 : 0
          const data = all.slice(from, from + limit)
          return { data, cursor: { next: data.at(-1)?.id } }
        },
      },
      session: {
        prompt: say("prompt"), interrupt: say("interrupt"),
        switchModel: async (input) => {
          told.push(["switchModel", input])
          state.session = { ...state.session, model: input.model }
          state.current = { providerID: input.model.providerID, modelID: input.model.id, variant: input.model.variant }
        },
      },
      permission: { reply: async (input) => { told.push(["reply", input]); state.permissions = [] } },
    },
    ui: {
      router: { current: () => state.route }, format: { path: (file) => file },
      model: { current: () => state.current, variant: { list: () => (state.current.modelID === "m1" ? ["high"] : []) } },
    },
  }
  return { state, told, reporter: new Reporter(context, folder, 4242) }
}

function ask(socket, request) {
  return new Promise((done, failed) => {
    const stream = net.connect(socket, () => stream.write(JSON.stringify(request) + "\n"))
    let text = ""
    stream.on("data", (part) => (text += part)).on("end", () => done(JSON.parse(text))).on("error", failed)
  })
}

test("the report and what it is asked for", async () => {
  const folder = fs.mkdtempSync(path.join(os.tmpdir(), "varp-live-"))
  const { state, told, reporter } = openCode(folder)
  const said = async () => {
    reporter.changed = true
    reporter.look()
    await new Promise((done) => setTimeout(done, 20))
    reporter.changed = true
    reporter.look()
    assert.equal(reporter.failed, undefined)
    return JSON.parse(fs.readFileSync(reporter.file, "utf8"))
  }
  reporter.start()
  const start = await said()
  assert.deepEqual([start.pid, start.session.id, start.can], [4242, "new-4242", ["message", "commands"]])
  assert.equal(fs.statSync(reporter.file).mode & 0o777, 0o600)

  state.route = { type: "session", sessionID: "ses_1" }
  // What the terminal has not loaded.
  state.older = Array.from({ length: 250 }, (_, n) => user(`msg_0${String(n).padStart(3, "0")}`, "Old"))
  state.messages = [
    user("msg_1", "Hi"),
    { ...assistant("msg_2", [{ type: "text", text: "Yes" }], 5), tokens: { input: 100, output: 50, reasoning: 0, cache: { read: 100, write: 0 } } },
  ]
  const now = await said()
  assert.notEqual(now.chat, start.chat)
  assert.ok(!fs.existsSync(path.join(folder, start.chat)))
  const talk = lines(path.join(folder, now.chat))
  assert.equal(talk.length, 252)
  assert.deepEqual([talk[0].id, talk[249].id, talk[250].id], ["msg_0000", "msg_0249", "msg_1"])
  await said()
  assert.equal(lines(path.join(folder, now.chat)).length, 252)
  assert.deepEqual(now.meters, [{ id: "context", label: "Context", used: 250, size: 1000 }])
  assert.deepEqual(now.choices.models.map((m) => m.id), ["p/m1", "q/x/y"])
  assert.deepEqual(now.choices.efforts.map((m) => m.id), ["default", "high"])
  assert.equal(now.effort, undefined)

  const socket = path.join(folder, now.socket)
  const code = async (request) => (await ask(socket, { session: "ses_1", ...request })).error?.code
  assert.equal(await code({ do: "effort", id: "high" }), undefined)
  assert.equal((await said()).effort, "high")
  assert.equal(await code({ do: "effort", id: "huge" }), "bad_request")
  assert.equal(await code({ do: "say", text: "Go\non" }), undefined)
  assert.equal(await code({ do: "say", text: "Lost", session: "ses_9" }), "stale")
  assert.equal(await code({ do: "dance" }), "bad_request")
  assert.equal(await code({ do: "model", id: "q/x/y" }), undefined)
  // Picked in the terminal and not used yet: it counts for the next message.
  state.current = { providerID: "p", modelID: "m1", variant: "high" }
  assert.equal(await code({ do: "say", text: "Again" }), undefined)
  assert.equal(await code({ do: "interrupt" }), undefined)
  assert.deepEqual(told.splice(0), [
    ["switchModel", { sessionID: "ses_1", model: { providerID: "p", id: "m1", variant: "high" } }],
    ["prompt", { sessionID: "ses_1", text: "Go\non" }],
    ["switchModel", { sessionID: "ses_1", model: { providerID: "q", id: "x/y" } }],
    ["switchModel", { sessionID: "ses_1", model: { providerID: "p", id: "m1", variant: "high" } }],
    ["prompt", { sessionID: "ses_1", text: "Again" }],
    ["interrupt", { sessionID: "ses_1" }],
  ])

  // A helper asks.
  state.status = "running"
  state.permissions = [{ id: "per_1", sessionID: "ses_2", action: "shell", resources: ["ls *"], save: ["ls *"] }]
  const asking = await said()
  assert.equal(asking.state.is, "asking")
  assert.equal(asking.question.choices[1].text, "Always allow ls *")
  assert.equal(await code({ do: "answer", question: "per_0", choice: 1 }), "stale")
  assert.equal(await code({ do: "answer", question: "per_1", choice: 7 }), "bad_request")
  assert.equal(await code({ do: "answer", question: "per_1", choice: 3 }), undefined)
  assert.equal(await code({ do: "answer", question: "per_1", choice: 3 }), "stale")
  assert.deepEqual(told.splice(0), [["reply", { sessionID: "ses_2", requestID: "per_1", decision: "reject" }]])
  assert.equal((await said()).state.is, "working")

  // Two fields, one after the other.
  state.forms = [{
    id: "frm_1", sessionID: "ses_1", title: "Colour",
    fields: [{ key: "a", type: "string", options: [{ value: "r", label: "Red" }] }, { key: "b", type: "boolean" }],
  }]
  assert.equal((await said()).question.id, "frm_1:a")
  assert.equal(await code({ do: "answer", question: "frm_1:a", choice: 1 }), undefined)
  assert.equal((await said()).question.id, "frm_1:b")
  assert.equal(await code({ do: "answer", question: "frm_1:b", choice: 2 }), undefined)
  assert.deepEqual(told, [["form", { sessionID: "ses_1", formID: "frm_1", answer: { a: "r", b: false } }]])

  reporter.stop()
  assert.deepEqual(fs.readdirSync(folder), [])
})
