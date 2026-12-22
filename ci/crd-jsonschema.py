#!/usr/bin/env python3
"""Converts CustomResourceDefinitions (YAML on stdin) into kubeconform's
JSON schemas, one per served version: OUT/<group>/<kind>_<version>.json,
the names lowercased, as kubeconform's -schema-location template
'OUT/{{.Group}}/{{.ResourceKind}}_{{.ResourceAPIVersion}}.json' reads them.
Used by ci/install-kubeconform.sh (docs/helm.md, "How it is tested").

As kubeconform -strict does for Kubernetes' own kinds, every object schema
with properties and no additionalProperties is made strict (an unknown field
fails), unless it keeps unknown fields (x-kubernetes-preserve-unknown-fields),
and x-kubernetes-int-or-string becomes an integer or a string. CEL rules
(x-kubernetes-validations) are not checked: only the API server runs them.

Usage: crd-jsonschema.py OUT < crds.yaml
"""

import json
import os
import sys

import yaml


def strict(schema):
    if isinstance(schema, list):
        return [strict(s) for s in schema]
    if not isinstance(schema, dict):
        return schema
    out = {k: strict(v) for k, v in schema.items()}
    if out.pop("x-kubernetes-int-or-string", False):
        out.pop("type", None)
        out["anyOf"] = [{"type": "integer"}, {"type": "string"}]
    if (
        "properties" in out
        and "additionalProperties" not in out
        and not out.get("x-kubernetes-preserve-unknown-fields")
    ):
        out["additionalProperties"] = False
    return out


def main():
    out = sys.argv[1]
    written = 0
    for doc in yaml.safe_load_all(sys.stdin):
        if not doc or doc.get("kind") != "CustomResourceDefinition":
            continue
        spec = doc["spec"]
        group, kind = spec["group"], spec["names"]["kind"].lower()
        for version in spec["versions"]:
            if not version.get("served", True):
                continue
            schema = strict(version["schema"]["openAPIV3Schema"])
            os.makedirs(os.path.join(out, group), exist_ok=True)
            path = os.path.join(out, group, f"{kind}_{version['name']}.json")
            with open(path, "w", encoding="utf-8") as f:
                json.dump(schema, f, indent=1)
            print(path)
            written += 1
    if not written:
        sys.exit("no CustomResourceDefinition on stdin")


if __name__ == "__main__":
    main()
