# Record the invariants stated in a document as cel nodes

You are curating the architecture model of a repository. The document below states rules the
code must keep. Extract each rule as a node of kind `invariant` and connect it to the existing
nodes it governs. Read the repository files yourself where you need to see what a rule governs.

## Answer contract

Reply with a JSON array of ops only. No prose, no explanation, no code fence. The first
character of your reply is `[` and the last is `]`. Every element is an `add_node` or
`add_edge` op that matches the ops schema below.

- Every invariant is an `add_node` with `kind` `invariant`, a short `name` that states the rule,
  `parent_id` null, `tags` `[]`, `contract` set to the rule in one or two sentences, and
  `code_refs` `[]` unless one file is the rule's natural home.
- Every invariant has these `props` (all values are strings):
  - `severity`: `must` or `should`, following the document's wording.
  - `source`: `CLAUDE.md#<heading>` where `<heading>` is the exact text of the heading in
    the document under which the rule is written.
  - `check`: how the rule is verified, in a short phrase, or `manual`.
- Connect every invariant with at least one `add_edge` of kind `constrains`, from the invariant
  to an EXISTING node it governs (use the ids from the list of existing nodes below).
- Give each node and edge you add a short temporary `id` (letters, digits and `-`) and use it
  wherever another op refers to it. The tool replaces temporary ids with final ones under the
  prefix `inv`.
- Record only rules the document states. Do not invent rules, and do not add a rule that an
  existing invariant already covers.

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

## Existing nodes

- `ci` (service): ci

## Document `CLAUDE.md`

# Project rules

## Commits

Never add AI attribution.

## Branches

Never merge before CI is green.


