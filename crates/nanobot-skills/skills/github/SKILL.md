---
name: github
description: "Interact with GitHub using the `gh` CLI. Use `gh issue`, `gh pr`, `gh run`, and `gh api` for issues, pull requests, CI runs, and anything the CLI does not cover."
requires:
  bins: [gh]
---

# GitHub

Use the `gh` CLI. It is authenticated already, on a machine where the token
lives in the environment — never ask the user for a token, and never put one
in a command line where it lands in the shell history.

## Always say which repository

`gh` guesses the repository from the current directory's git remote. When you
are not in a checkout, or when the user named a repository, pass it:

```
gh issue list --repo owner/repo
gh pr view 42 --repo owner/repo
gh run list --repo owner/repo
```

A wrong repository is worse than no answer: it reads another project's issues
and reports them as this one's.

## The common ones

```
gh issue list --state open --limit 20
gh issue view 123 --comments
gh issue create --title "..." --body "..."
gh pr list --state open
gh pr view 42 --json title,body,files,reviews
gh pr diff 42
gh run list --limit 10
gh run view 123456 --log-failed
gh api repos/owner/repo/issues --paginate
```

`gh api` is the escape hatch: anything the CLI does not wrap is one REST
call away. Use `--paginate` for a list endpoint, or you get the first page
and think that is all of them.

## Reading a pull request properly

```
gh pr view 42 --json title,body,state,author,files,reviews,comments
```

One call gives the whole picture. Fetching the diff, the reviews and the
comments separately is three round trips for the same information.

## Before you push anything

- `gh pr create` creates a pull request. It does not push. Push first.
- A commit message is a summary of the change, in the imperative: "fix the
  off-by-one in the chunk reader", not "fixed" and not "changes".
- If the user did not ask for a pull request, do not open one.

## Failures

`gh` prints the API's error to stderr. Read it: a 404 usually means the
repository or the number is wrong, a 403 usually means the token lacks the
scope, and a 401 means the token is expired. Say which, rather than
reporting "GitHub failed".
