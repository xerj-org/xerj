// Written by `xerj init`, which updates this file when it is run again.
// Does what the XERJ hooks do in Claude Code: adds the lines of this project
// that answer a prompt to that prompt, and the code around the best matches
// to a search result, so the model has less to open. If anything fails, the
// prompt or the result is left as it was. Delete this file to turn it off.
import { spawn } from "node:child_process"

const XERJ = __XERJ__
const PROJECT = __PROJECT__

const hook = (session_id, event) =>
  new Promise((done) => {
    let out = ""
    const child = spawn(XERJ, ["init", "hook", "--project", PROJECT], {
      cwd: PROJECT,
      stdio: ["pipe", "pipe", "ignore"],
    })
    const timer = setTimeout(() => child.kill(), 7000)
    const end = (answer) => {
      clearTimeout(timer)
      done(answer)
    }
    child.on("error", () => end())
    child.on("close", () => {
      try {
        end(JSON.parse(out).hookSpecificOutput)
      } catch {
        end()
      }
    })
    child.stdin.on("error", () => {})
    child.stdout.setEncoding("utf8").on("data", (part) => (out += part))
    child.stdin.end(JSON.stringify({ cwd: PROJECT, session_id, ...event }))
  })

const search = async (session, prompt) =>
  (await hook(session, { hook_event_name: "UserPromptSubmit", prompt }))?.additionalContext

// The result of a search tool or a shell rg/grep, with code; undefined to keep it.
const withCode = async (session, tool, input, text) => {
  let event
  if (tool === "grep") {
    const { pattern, path, include } = input
    event = { tool_name: "Grep", tool_input: { pattern, path, glob: include, output_mode: "content" } }
  } else if ((tool === "shell" || tool === "bash") && /\b[ef]?grep\b|\brg\b/.test(input.command)) {
    event = { tool_name: "Bash", tool_input: { command: input.command }, cwd: input.workdir ?? PROJECT }
  }
  if (!event || !text) return
  event = { hook_event_name: "PostToolUse", tool_response: { mode: "content", content: text }, ...event }
  return (await hook(session, event))?.updatedToolOutput?.content
}

export default {
  id: "xerj",
  // OpenCode 2
  async setup(ctx) {
    await ctx.session.hook("prompt", async (event) => {
      const found = await search(event.sessionID, event.prompt.text)
      if (found) event.prompt.text += "\n\n" + found
    })
    await ctx.tool.hook("execute.after", async (event) => {
      if (event.status !== "completed") return
      const text = event.result.content?.map((part) => part.text ?? "").join("\n")
      const found = await withCode(event.sessionID, event.tool, event.input, text)
      if (!found) return
      event.result = { ...event.result, content: [{ type: "text", text: found }] }
      if (typeof event.result.output === "string") event.result.output = found
    })
  },
  // OpenCode 1.18.29 and newer 1.x
  async server() {
    return {
      "chat.message": async (input, output) => {
        const part = output.parts.find((p) => p.type === "text" && !p.synthetic)
        const found = part && (await search(input.sessionID, part.text))
        if (found) part.text += "\n\n" + found
      },
      "tool.execute.after": async (input, output) => {
        const found = await withCode(input.sessionID, input.tool, input.args ?? {}, output.output)
        if (found) output.output = found
      },
    }
  },
}
