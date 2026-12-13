---
name: tmux
description: Drive an interactive terminal program — a CLI that needs a TTY — by sending keystrokes to a tmux pane and reading what it prints. Use for interactive installers, REPLs, and anything that prompts.
requires:
  bins: [tmux]
---

# tmux

Some commands need a terminal: an installer that asks questions, a REPL, a
password prompt. Running them with a pipe gives them a broken stdin and they
hang or fail strangely.

tmux gives them a real pseudo-terminal, and lets you look at what they
printed without waiting for them to finish.

## The shape

```
tmux new-session -d -s work -x 200 -y 50
tmux send-keys -t work "npm install" Enter
tmux capture-pane -p -t work
```

- `new-session -d` starts it detached. Without `-d` it takes over the
  terminal.
- `send-keys` sends keystrokes. The literal word `Enter` is a key name, not
  text — quote it and put it last.
- `capture-pane -p` prints the pane's current contents. `-S -100` includes
  the last hundred lines of scrollback, which is where the answer usually
  is.

## Reading the result

`capture-pane` shows the *screen*, not the scrollback, unless you ask for
more. A program that printed its answer and exited leaves an empty pane, so
capture with `-S -` to get the whole history:

```
tmux capture-pane -p -S - -t work
```

Wait for the program before capturing. A sleep of one or two seconds is
usually enough; a loop that checks for the expected output is better.

## Cleaning up

```
tmux kill-session -t work
```

A session left running holds a process that nobody is watching. Kill it
when the task is done.

## When not to use it

For a command that runs and exits, a plain shell command is better: it is
faster, its output is captured directly, and there is nothing to clean up.
Reach for tmux when the command *waits for input*.
