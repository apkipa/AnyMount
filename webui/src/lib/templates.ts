export interface GraphTemplate {
  id: string;
  label: string;
  description: string;
  toml: string;
}

export const GRAPH_TEMPLATES: GraphTemplate[] = [
  {
    id: "basic",
    label: "Local + Cache",
    description: "Expose a local folder with block caching over WebDAV.",
    toml: `version = 1

[nodes.src]
type = "local"
path = "."
writable = false

[nodes.cached]
type = "block_cache"
input = "src"
budget = "32 MiB"

[sinks.webdav]
type = "webdav"
root = "cached"
listen = "127.0.0.1:0"
`,
  },
  {
    id: "archive",
    label: "Archive Unpack",
    description: "Mount ZIP / 7z / RAR archives transparently as virtual folders.",
    toml: `version = 1

[nodes.raw]
type = "local"
path = "."
writable = false

[nodes.unpacked]
type = "unpack"
input = "raw"

[nodes.cached]
type = "block_cache"
input = "unpacked"
budget = "64 MiB"

[sinks.webdav]
type = "webdav"
root = "cached"
listen = "127.0.0.1:0"
`,
  },
  {
    id: "overlay",
    label: "Writable Overlay",
    description: "Keep source read-only while capturing edits in an in-memory upper layer.",
    toml: `version = 1

[nodes.base]
type = "local"
path = "."
writable = false

[nodes.upper]
type = "memfs"
quota = "64 MiB"

[nodes.merged]
type = "overlay"
layers = ["base"]
upper = "upper"
whiteout = "memory"

[sinks.webdav]
type = "webdav"
root = "merged"
listen = "127.0.0.1:0"
`,
  },
  {
    id: "blank",
    label: "Blank Graph",
    description: "Start from an empty canvas with a single in-memory VFS node.",
    toml: `version = 1

[nodes.workspace]
type = "memfs"
quota = "64 MiB"
`,
  },
];
