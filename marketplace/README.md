# cove skill marketplace

English · [简体中文](README.zh-CN.md)

cove embeds this directory at build time. `/config skills marketplace` and
`/config skills install <name>` use it offline by default.

## Layout

```
marketplace/
  registry.json             Skill catalog
  skills/<name>/SKILL.md    Instructions with name and description in YAML front matter
```

Each item in the `registry.json` array looks like this:

```json
{"name": "dockerize", "description": "Docker: Dockerfile, compose, build, push.", "description_zh": "容器化：编写 Dockerfile 和 Compose 配置，构建并推送镜像。", "url": "skills/dockerize/SKILL.md", "author": "Author"}
```

`url` is a path relative to `registry.json` or an absolute `https://` URL.
Use the same `name` in both languages. The Chinese UI uses `description_zh`
when available and falls back to `description`. Built-in `SKILL.md` descriptions
and instructions stay in English regardless of the interface language.

## Add a skill

1. Create `skills/<name>/SKILL.md`. Use only lowercase letters, digits and hyphens in the name.
2. Add an entry to `registry.json`.
3. Add the file to `MARKETPLACE_SKILLS` in `src/extensions/skills.rs` so the build includes it.

## Use another marketplace

Set `skills_registry` at the root of `~/.cove/config.json` to either:

- `https://…/registry.json` to load over HTTPS and resolve relative URLs against that address;
- a local `registry.json` file or the directory that contains it.

To host a remote marketplace, publish this directory unchanged on any static file server, including a Git host's raw file service.
