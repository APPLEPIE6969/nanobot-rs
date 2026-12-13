---
name: skill-creator
description: Create or update skills. Use when designing, structuring or packaging a skill.
---

# Skill Creator

A skill is a directory with a `SKILL.md` in it:

```
<workspace>/skills/my-skill/SKILL.md
```

## The file

```markdown
---
name: my-skill
description: One sentence saying when to use this.
---

The instructions.
```

The frontmatter is YAML. `name` must match the directory name, and the name
must be lower-case letters, digits and dashes. The description is the only
thing the model sees until it decides to read the skill, so it has to say
*when* to use it, not what the skill is about.

## Writing the description

Bad: "A skill about commit messages." The model cannot tell when to reach
for it.

Good: "Write commit messages. Use when the user asks for a commit, a commit
message, or help naming one."

Both the trigger and the subject belong in the description. A model choosing
between twenty skills is looking for the trigger.

## Writing the body

The body is an instruction to an agent that has not seen this problem
before. It should:

- Say what to do, concretely. "Run `git log --oneline -10`" beats "look at
  the history".
- Give the exact commands, when there are commands.
- Say what to do when the obvious thing fails.
- Be short. A skill that is a wall of text is a skill that will not be read
  carefully.

Do not repeat what the model already knows. Do not write a tutorial. Write
the procedure.

## Requirements

A skill can declare what it needs:

```yaml
requires:
  bins: [gh, jq]
  env: [GITHUB_TOKEN]
```

A skill whose requirements are not met is reported as unavailable and is not
offered at all. That is better than offering it and failing halfway through
a task.

## Testing it

Put the skill in the workspace, then ask the agent something that should
trigger it. If it does not reach for the skill, the description is wrong —
not the body. If it reaches for the skill and then does the wrong thing, the
body is wrong.

## Naming

Short and descriptive: `commit-messages`, `weather-forecast`,
`release-notes`. The name shows up in the model's list of choices.
