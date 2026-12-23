// Written by `xerj init`, which updates this file when it is run again.
// Adds the XERJ index search for a prompt to that prompt, as the Claude Code
// hook does, so the model starts with the matching lines. If anything fails
// the prompt is left as it was. Delete this file to turn it off.
import { spawn } from "node:child_process"

const XERJ = __XERJ__
const PROJECT = __PROJECT__

const search = (session_id, prompt) =>
  new Promise((done) => {
    let out = ""
    const child = spawn(XERJ, ["init", "hook", "--project", PROJECT], {
      cwd: PROJECT,
      stdio: ["pipe", "pipe", "ignore"],
    })
    const timer = setTimeout(() => child.kill(), 7000)
    const end = (text) => {
      clearTimeout(timer)
      done(text)
    }
    child.on("error", () => end())
    child.on("close", () => {
      try {
        end(JSON.parse(out).hookSpecificOutput.additionalContext)
      } catch {
        end()
      }
    })
    child.stdin.on("error", () => {})
    child.stdout.setEncoding("utf8").on("data", (part) => (out += part))
    child.stdin.end(JSON.stringify({ hook_event_name: "UserPromptSubmit", cwd: PROJECT, session_id, prompt }))
  })

export default {
  id: "xerj",
  // OpenCode 2
  async setup(ctx) {
    await ctx.session.hook("prompt", async (event) => {
      const found = await search(event.sessionID, event.prompt.text)
      if (found) event.prompt.text += "\n\n" + found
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
    }
  },
}
