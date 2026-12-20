---
paths:
  - ".claude/skills/**"
---

# The hatel skill

- The installer and the release workflow copy only `SKILL.md`: a supporting file ships only once
  both packaging paths copy it.
- An installed `~/.claude/skills/hatel` outranks this project's copy, so `/hatel` here runs the
  installed one until the edited file is installed.
