---
name: tokenrunway
description: Check the user's AI allowance with the tokenrunway MCP tools (check_runway, wait_for_reset, will_it_fit) before and during long tasks, and pause until the limit resets when Tokenrunway says the allowance is nearly used up. Use it at the start of any multi-step task, every so often while one runs, and whenever the user asks how much allowance or runway is left.
---

# Tokenrunway

Tokenrunway watches the user's AI plans: the 5-hour, daily, weekly and monthly windows, plus credit limits that reset. The user chose a point, such as "10% left", where you should stop and wait for the reset instead of using up what's left. That way the rest stays free for the user, and your work doesn't break off halfway when the limit runs out.

## When to check

- **Before you start** a task with more than a few steps: call `check_runway`.
- **While it runs**: call `check_runway` again between major steps. That means every 10 to 20 tool calls, or before something big like a full test run, a large refactor or a long research pass.
- **When the user asks** how much is left.

Checking costs almost nothing. Don't skip it on long tasks.

## What the answer means

`check_runway` returns an `action`:

- **`continue`**: keep working.
- **`unknown`**: Tokenrunway can't tell. The app may not be running, or it doesn't track this plan. Keep working, and don't check again for a while.
- **`pause`**: a window that resets is at or below the user's pause point. Do the following:
  1. **Reach a safe stopping point.** Finish the edit you're making, so nothing is left half-written or broken. Don't start anything new.
  2. **Tell the user in one or two lines** which limit was hit, how much is left, and when it resets. For example: "Pausing: Claude 5-hour has 8% left. It resets at 14:20, and I'll carry on then."
  3. **Call `wait_for_reset`.** It waits and returns when the limit resets, or after a while if it hasn't yet. If it returns `pause` again, call it again. Keep going until it returns `continue` or `unknown`.
  4. **Resume** the task where you left off. Briefly re-read your plan or todo list first.

Waiting can take hours, or days for a weekly window. That's expected: the user set this up so their agents pause and pick up again by themselves. Say so once when you pause, and don't comment on every `wait_for_reset` call.

## Before a big task

`will_it_fit` estimates whether a task fits what's left, from similar past sessions. Pass the `kind` of work, and the `project` (the repository's folder name) if it isn't the current folder. Use it before a large task, or when the user asks whether something will fit.

- **`fits`** or **`unknown`**: go ahead.
- **`tight`** or **`wont_fit`**: tell the user in a line, and suggest splitting the task or starting after the reset. Then do what they choose. It's an estimate, not a limit.

## If your tool calls are refused

The user may have Tokenrunway hold tool calls at the pause point. The refusal says so. Tell the user where you got to, call `wait_for_reset` until it says `continue`, then pick up from there. Don't look for another way to do the work, and don't lift the pause yourself: `tokenrunway continue` is for the user to run.

## The user decides

If the user tells you to keep going anyway, or to stop waiting, do what they say. The pause protects their allowance, so it's their call. If they ask you to pause at a different point, tell them it's set in Tokenrunway → Settings → Agents.
