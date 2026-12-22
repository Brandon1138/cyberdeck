/** Render only the completed ACP response. Tool titles and approval prompts
 * preceding the last clear-screen are never part of a worker's result. */
export function terminalOutput(lines: string[]): string {
  if (lines[0] === "Grok Build response" && lines.at(-1) === "Grok>") {
    return lines.slice(1,-1).join("\n") || "No useful provider output yet";
  }
  const meaningful = lines.filter((line) => !isTerminalChrome(line));
  const promptIndex = meaningful.findLastIndex(isUserPromptLine);
  return meaningful.slice(promptIndex + 1).join("\n") || "No useful provider output yet";
}

function isTerminalChrome(line: string): boolean {
  const content = line
    .replace(/^[\s─━═╭╰│┌└┐┘▀▄]+/u, "")
    .replace(/[\s─━═╭╰│┌└┐┘▀▄]+$/u, "");
  return /^(CYBERDECK|Claude Code|OpenAI Codex|Tips for getting|Tip:\s*(?:Use|Try the Desktop app|Paste an image with Ctrl\+V)|What's new|Use \/skills|Try "|← for agents|Starting MCP|Running .* hook|No output yet)/i.test(content)
    || /^https:\/\/chatgpt\.com\/codex\?app-landing-page=true$/i.test(content)
    || /^(?:model|directory):\s+/i.test(content)
    || /^(?:tab to queue message|\d+% context left)$/i.test(content)
    || /^(?:›|❯|>)\s*$/u.test(content)
    || /^\? for shortcuts\b/iu.test(content)
    || /^Working(?:…|\.\.\.)?$/i.test(content)
    || /esc to interrupt|ctrl\+g to edit|ctrl\+c to stop|permission mode|plan mode on|shift\+tab to cycle|Add a follow-up|Composing(?: \d+ tokens)?$/i.test(content)
    || /^(?:›\s*)?(?:Explain this codebase|Describe a task for a new session|Ask about this codebase)$/i.test(content)
    || /Cursor is waiting for you|Composer \d|Gemini .* · (?:low|medium|high|xhigh|max)(?:\s+\([^)]+\))?$/i.test(content)
    || /^(?:Worked|Cogitated|Reasoned) for \d/i.test(content)
    || content === "";
}

function isUserPromptLine(line: string): boolean {
  return /^(?:›|❯|>)\s+\S/u.test(line)
    && !/^>\s*(?:Plan|Auto|Accept edits) mode:/iu.test(line);
}
