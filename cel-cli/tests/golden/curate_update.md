# Describe one part of a repository as a cel model

You are curating the architecture model of a repository. The model is a set of nodes (boxes)
and edges (arrows) kept in `.cel/`. Your job is to describe ONE curation unit of the
repository by proposing operations on the model. Read the repository files yourself to learn
what the unit does; the facts below only say where to look.

## Task

The unit is already in the model (shown below). Bring it up to date with the repository: keep the ids of elements that still exist, use `update_node`, `update_edge`, `remove_node` and `remove_edge` for changes, and `add_node` and `add_edge` for what is missing.

## Answer contract

Reply with a JSON array of ops only. No prose, no explanation, no code fence. The first
character of your reply is `[` and the last is `]`. Every element is an op that matches the ops
schema below.

- Give every node and edge you add a short temporary `id` (letters, digits and `-`). Use the
  same temporary id wherever another op refers to it (`parent_id`, `from`, `to`, `node`). The
  tool replaces temporary ids with final ones, so do not try to make them pretty.
- Every node you add has an `id`, `kind`, `name`, `parent_id`, `tags`, `contract`, `code_refs`
  (use `[]`, `""` or `null` when there is nothing to say). `kind` must be a node kind of the
  vocabulary and an edge `kind` must be an edge kind of the vocabulary.
- A `code_refs` entry is `{"path": "<file at HEAD>", "symbol": "<exported name, or empty>"}`. The
  path must exist in the repository; for TypeScript the symbol must be an exported name of that
  file. Leave `symbol` empty when the node is the whole file or directory.
- New node ids will be placed under the prefix `web`. Edges you add must touch at
  least one node of this unit.
- Do not write `level:` tags; the tool tags each node with its level.
- This project declares no areas: do not add `area:` tags.
- Stay inside the unit: do not modify or remove elements that are not part of it.
- Respect the conventions: a container node has between the minimum and maximum number of
  children given below.
- Do not add two nodes with the same name under one parent, or two edges with the same
  `from`, `kind` and `to`.

## Ops schema

```json
{
  "$defs": {
    "CodeRef": {
      "additionalProperties": false,
      "description": "An anchor from a node into the codebase.",
      "properties": {
        "codebase": {
          "description": "Which of the manifest's codebases the path is in. Needed once there are several.",
          "type": [
            "string",
            "null"
          ]
        },
        "path": {
          "description": "Relative to the codebase's folder, or to the repository when it has none.",
          "type": "string"
        },
        "symbol": {
          "type": "string"
        }
      },
      "required": [
        "path",
        "symbol"
      ],
      "type": "object"
    },
    "Edge": {
      "additionalProperties": false,
      "properties": {
        "from": {
          "$ref": "#/$defs/Id"
        },
        "id": {
          "$ref": "#/$defs/Id"
        },
        "kind": {
          "$ref": "#/$defs/Kind"
        },
        "label": {
          "type": "string"
        },
        "to": {
          "$ref": "#/$defs/Id"
        }
      },
      "required": [
        "id",
        "from",
        "to",
        "kind",
        "label"
      ],
      "type": "object"
    },
    "EdgePatch": {
      "additionalProperties": false,
      "description": "Partial edge update; endpoints must still resolve after the patch.",
      "properties": {
        "from": {
          "anyOf": [
            {
              "$ref": "#/$defs/Id"
            },
            {
              "type": "null"
            }
          ]
        },
        "kind": {
          "anyOf": [
            {
              "$ref": "#/$defs/Kind"
            },
            {
              "type": "null"
            }
          ]
        },
        "label": {
          "type": [
            "string",
            "null"
          ]
        },
        "to": {
          "anyOf": [
            {
              "$ref": "#/$defs/Id"
            },
            {
              "type": "null"
            }
          ]
        }
      },
      "type": "object"
    },
    "Id": {
      "maxLength": 64,
      "pattern": "^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$",
      "type": "string"
    },
    "Kind": {
      "minLength": 1,
      "type": "string"
    },
    "Node": {
      "additionalProperties": false,
      "properties": {
        "code_refs": {
          "items": {
            "$ref": "#/$defs/CodeRef"
          },
          "type": "array"
        },
        "contract": {
          "type": "string"
        },
        "id": {
          "$ref": "#/$defs/Id"
        },
        "kind": {
          "$ref": "#/$defs/Kind"
        },
        "name": {
          "type": "string"
        },
        "notes": {
          "description": "Markdown design rationale. Omitted from the file when empty.",
          "type": "string"
        },
        "parent_id": {
          "anyOf": [
            {
              "$ref": "#/$defs/Id"
            },
            {
              "type": "null"
            }
          ]
        },
        "props": {
          "additionalProperties": {
            "type": "string"
          },
          "description": "Kind-specific attributes (an invariant's `severity` and `source`). Omitted when empty.",
          "type": "object"
        },
        "tags": {
          "items": {
            "type": "string"
          },
          "type": "array"
        }
      },
      "required": [
        "id",
        "kind",
        "name",
        "tags",
        "contract",
        "code_refs"
      ],
      "type": "object"
    },
    "NodePatch": {
      "additionalProperties": false,
      "description": "Partial node update. `parent_id` is doubly optional: absent leaves the parent alone, `null`\ndetaches the node to the top level.",
      "properties": {
        "code_refs": {
          "items": {
            "$ref": "#/$defs/CodeRef"
          },
          "type": [
            "array",
            "null"
          ]
        },
        "contract": {
          "type": [
            "string",
            "null"
          ]
        },
        "kind": {
          "anyOf": [
            {
              "$ref": "#/$defs/Kind"
            },
            {
              "type": "null"
            }
          ]
        },
        "name": {
          "type": [
            "string",
            "null"
          ]
        },
        "notes": {
          "type": [
            "string",
            "null"
          ]
        },
        "parent_id": {
          "anyOf": [
            {
              "$ref": "#/$defs/Id"
            },
            {
              "type": "null"
            }
          ]
        },
        "props": {
          "additionalProperties": {
            "type": "string"
          },
          "type": [
            "object",
            "null"
          ]
        },
        "tags": {
          "items": {
            "type": "string"
          },
          "type": [
            "array",
            "null"
          ]
        }
      },
      "type": "object"
    },
    "Op": {
      "description": "The command set shared by the UI and agents.",
      "oneOf": [
        {
          "additionalProperties": false,
          "properties": {
            "node": {
              "$ref": "#/$defs/Node"
            },
            "op": {
              "const": "add_node",
              "type": "string"
            }
          },
          "required": [
            "op",
            "node"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "properties": {
            "id": {
              "$ref": "#/$defs/Id"
            },
            "op": {
              "const": "update_node",
              "type": "string"
            },
            "patch": {
              "$ref": "#/$defs/NodePatch"
            }
          },
          "required": [
            "op",
            "id",
            "patch"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "properties": {
            "id": {
              "$ref": "#/$defs/Id"
            },
            "op": {
              "const": "remove_node",
              "type": "string"
            }
          },
          "required": [
            "op",
            "id"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "properties": {
            "edge": {
              "$ref": "#/$defs/Edge"
            },
            "op": {
              "const": "add_edge",
              "type": "string"
            }
          },
          "required": [
            "op",
            "edge"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "properties": {
            "id": {
              "$ref": "#/$defs/Id"
            },
            "op": {
              "const": "update_edge",
              "type": "string"
            },
            "patch": {
              "$ref": "#/$defs/EdgePatch"
            }
          },
          "required": [
            "op",
            "id",
            "patch"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "properties": {
            "id": {
              "$ref": "#/$defs/Id"
            },
            "op": {
              "const": "remove_edge",
              "type": "string"
            }
          },
          "required": [
            "op",
            "id"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "description": "Creates or replaces the machine of `node`, which must exist and be of kind `statechart`.",
          "properties": {
            "chart": {
              "$ref": "#/$defs/Statechart"
            },
            "node": {
              "$ref": "#/$defs/Id"
            },
            "op": {
              "const": "set_machine",
              "type": "string"
            }
          },
          "required": [
            "op",
            "node",
            "chart"
          ],
          "type": "object"
        },
        {
          "additionalProperties": false,
          "properties": {
            "node": {
              "$ref": "#/$defs/Id"
            },
            "op": {
              "const": "remove_machine",
              "type": "string"
            }
          },
          "required": [
            "op",
            "node"
          ],
          "type": "object"
        }
      ]
    },
    "State": {
      "additionalProperties": false,
      "description": "A state. Its id is tool-generated and never edited; `name` is only a label, so renaming or\nmoving a state leaves every transition that targets it untouched.",
      "properties": {
        "entry": {
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "exit": {
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "id": {
          "$ref": "#/$defs/Id"
        },
        "initial": {
          "anyOf": [
            {
              "$ref": "#/$defs/Id"
            },
            {
              "type": "null"
            }
          ],
          "description": "The direct child entered first. Required for compound states, forbidden otherwise."
        },
        "kind": {
          "$ref": "#/$defs/StateKind"
        },
        "name": {
          "type": "string"
        },
        "states": {
          "items": {
            "$ref": "#/$defs/State"
          },
          "type": "array"
        },
        "transitions": {
          "items": {
            "$ref": "#/$defs/Transition"
          },
          "type": "array"
        }
      },
      "required": [
        "id",
        "name",
        "kind",
        "entry",
        "exit",
        "transitions",
        "states"
      ],
      "type": "object"
    },
    "StateKind": {
      "enum": [
        "atomic",
        "compound",
        "parallel",
        "final"
      ],
      "type": "string"
    },
    "Statechart": {
      "additionalProperties": false,
      "description": "A machine definition by name only: guards and actions are names, implementations live in code.",
      "properties": {
        "root": {
          "$ref": "#/$defs/State"
        }
      },
      "required": [
        "root"
      ],
      "type": "object"
    },
    "Transition": {
      "additionalProperties": false,
      "description": "A transition. Its id is tool-generated and never edited, so changing the target, guard or\nactions is a modification instead of a remove plus an add. Order within a state is the\npriority order for `always` transitions, so reordering siblings is reported as\n`TransitionField::Order`. Reordering child states is not a change.",
      "properties": {
        "actions": {
          "items": {
            "type": "string"
          },
          "type": "array"
        },
        "guard": {
          "type": [
            "string",
            "null"
          ]
        },
        "id": {
          "$ref": "#/$defs/Id"
        },
        "target": {
          "anyOf": [
            {
              "$ref": "#/$defs/Id"
            },
            {
              "type": "null"
            }
          ],
          "description": "`None` is an internal transition: actions run and the state stays."
        },
        "trigger": {
          "$ref": "#/$defs/Trigger"
        }
      },
      "required": [
        "id",
        "trigger",
        "actions"
      ],
      "type": "object"
    },
    "Trigger": {
      "description": "What fires a transition.",
      "oneOf": [
        {
          "properties": {
            "type": {
              "const": "event",
              "type": "string"
            },
            "value": {
              "type": "string"
            }
          },
          "required": [
            "type",
            "value"
          ],
          "type": "object"
        },
        {
          "properties": {
            "type": {
              "const": "always",
              "type": "string"
            }
          },
          "required": [
            "type"
          ],
          "type": "object"
        },
        {
          "properties": {
            "type": {
              "const": "after",
              "type": "string"
            },
            "value": {
              "type": "string"
            }
          },
          "required": [
            "type",
            "value"
          ],
          "type": "object"
        },
        {
          "properties": {
            "type": {
              "const": "invoke_done",
              "type": "string"
            }
          },
          "required": [
            "type"
          ],
          "type": "object"
        }
      ]
    }
  },
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "items": {
    "$ref": "#/$defs/Op"
  },
  "title": "Array_of_Op",
  "type": "array"
}
```

## Vocabulary

```json
{
  "areas": [],
  "edge_kinds": [
    {
      "description": "The source invokes the target synchronously.",
      "name": "calls"
    },
    {
      "description": "The source needs the target to build or run.",
      "name": "depends"
    },
    {
      "description": "The source reads state the target holds.",
      "name": "reads"
    },
    {
      "description": "The source changes state the target holds.",
      "name": "writes"
    },
    {
      "description": "The source sends messages to the target.",
      "name": "publishes"
    },
    {
      "description": "The source receives messages from the target.",
      "name": "subscribes"
    },
    {
      "description": "The source invariant governs the target.",
      "name": "constrains"
    }
  ],
  "levels": [
    {
      "depth": 1,
      "name": "system"
    },
    {
      "depth": 2,
      "name": "component"
    },
    {
      "depth": 3,
      "name": "part"
    }
  ],
  "node_kinds": [
    {
      "description": "The whole product or a large part of it, as one box.",
      "name": "system",
      "shape": "rounded"
    },
    {
      "description": "A deployable process that runs on its own.",
      "name": "service",
      "shape": "box"
    },
    {
      "description": "A cohesive part of a service or library with one concern.",
      "name": "module",
      "shape": "box"
    },
    {
      "description": "Code shared by several components, not deployed alone.",
      "name": "library",
      "shape": "box"
    },
    {
      "description": "An entrypoint that reacts to a request, message or schedule.",
      "name": "handler",
      "shape": "pill"
    },
    {
      "description": "A database, cache or file area that holds state.",
      "name": "store",
      "shape": "cylinder"
    },
    {
      "description": "A channel that carries messages between components.",
      "name": "queue",
      "shape": "pipe"
    },
    {
      "description": "A contract between components: an API, schema or message format.",
      "name": "protocol",
      "shape": "hexagon"
    },
    {
      "description": "A person or outside system that interacts with the product.",
      "name": "actor",
      "shape": "pill"
    },
    {
      "description": "A rule the code must keep.",
      "name": "invariant",
      "shape": "rounded"
    },
    {
      "description": "A container that only organises other nodes.",
      "name": "group",
      "shape": "rounded"
    }
  ]
}
```

## Conventions

```json
{
  "ids": {
    "separator": "-"
  },
  "max_children": 8,
  "min_children": 3
}
```

## Project guide

# Curation guide

How this repository's architecture is described in `.cel/`. Fill in each section; agents and
humans curating the model read it before they draw anything.

## Terminology

Words this project uses with a specific meaning, and what they mean here.

## What counts as a component

What earns a node: the size, the boundary, the kind of thing worth drawing.

## What to leave out

What stays out of the model: generated code, tests, scripts, glue.

## Naming

How nodes are named, and what their ids look like.

## Invariants

Rules the code must keep, and where each one is written down.

## Decisions

Which decisions deserve a record. Architecture decision records say how the system works and why:
how services communicate, what owns which data, which process a change follows. Before designing,
look up the records that apply (list_adrs, or `cel adr list`) and follow them. Record a decision
when it is made (record_adr, or `cel adr add`) with its reasoning, assumptions and constraints. To
change one, record a new decision that supersedes it; never edit or delete the old one.

## Working with an agent

For non-trivial work, an agent starts a release for the feature, creates its plans, then a
layer, and keeps both current as it goes (plan_start, plan_done, apply_ops), so you can watch the
work take shape live. It links each plan step to the layer node it builds and runs check_rules
before finishing. When it needs an answer from you it blocks that step with a question and waits
for your reply in the plan's chat. A release ships only when all of its plans are complete and
nothing is blocked, and you sign it off.

The project is registered with the cel server: agents connect to the project's own MCP URL,
which `cel projects show` prints.


## Curation unit

```json
{
  "budget": {
    "max_nodes": 5
  },
  "facts": {
    "entrypoints": [
      "web/src/index.ts"
    ],
    "file_count": 3,
    "languages": {
      "typescript": 2
    },
    "manifests": [
      {
        "dir": "web",
        "kind": "npm",
        "path": "web/package.json"
      }
    ],
    "schema_files": []
  },
  "id": "component:web",
  "id_prefix": "web",
  "kind": "component",
  "paths": [
    "web/**"
  ]
}
```

## Existing model of this unit

```json
{
  "edges": [
    {
      "from": "web-web-app",
      "id": "web-web-app-calls-helpers",
      "kind": "calls",
      "label": "",
      "to": "web-helpers"
    }
  ],
  "nodes": [
    {
      "code_refs": [
        {
          "path": "web/src/util.ts",
          "symbol": "helper"
        }
      ],
      "contract": "",
      "id": "web-helpers",
      "kind": "module",
      "name": "Helpers",
      "parent_id": null,
      "tags": [
        "level:1"
      ]
    },
    {
      "code_refs": [
        {
          "path": "web/src/index.ts",
          "symbol": "run"
        }
      ],
      "contract": "",
      "id": "web-web-app",
      "kind": "service",
      "name": "Web App",
      "parent_id": null,
      "tags": [
        "level:1"
      ]
    }
  ]
}
```

