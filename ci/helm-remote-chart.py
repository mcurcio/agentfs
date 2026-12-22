#!/usr/bin/env python3
"""Render tests of charts/agentfs-remote (docs/helm.md, "How it is tested"):
each mode rendered with helm and checked object by object, field by field,
then written to OUT/<mode>.yaml for ci/helm-remote-chart.sh to validate
against the Kubernetes and ESO schemas with kubeconform.

  plain        the remote object (Secret) and its grant, nothing else;
  class-*      plus the StorageClass on the driver's git server mirroring
               the remote, its patch remote the home, the remote or none;
  eso          the GitHub App token: the generator and the ExternalSecret
               writing the whole remote object, no Secret of the chart's;
               its template's data is the plain Secret's, plus the token's
               credential line;
  eso-class    both;
  eso-perm-*   the token's permissions: empty (contents write) and the
               user's own map alone, never merged with contents write.

Every mode's grant is kept on uninstall (helm.sh/resource-policy: keep),
so it outlives the Secret (docs/helm.md "Remotes").

Usage: helm-remote-chart.py OUT
"""

import json
import os
import subprocess
import sys

import yaml

CHART = "charts/agentfs-remote"
NS = "agentfs-csi"
NAME = "example-remote"
OBJECT = f"agentfs-remote-{NAME}"
CA = "-----BEGIN CERTIFICATE-----\nMIIB{{x}}\n-----END CERTIFICATE-----\n"
BASE = {
    "name": NAME,
    "config": {"url": "https://git.example.com/example/history.git", "proxy": "http://proxy:3128"},
    "claimNamespaces": ["team-a", "team-b"],
    "files": {"agentfsCAInfo": CA},
}
CREDENTIALS = "username=agentfs\npassword=example\n"
APP = {
    "enabled": True,
    "appID": "12345",
    "installID": "67890",
    "repositories": ["history"],
    "privateKey": {"secretName": "example-app-key", "key": "private-key.pem"},
}
CONFIG = (
    f'[remote "{NAME}"]\n'
    '\tproxy = "http://proxy:3128"\n'
    '\turl = "https://git.example.com/example/history.git"\n'
)
SECRET_PARAMETERS = {
    "csi.storage.k8s.io/provisioner-secret-name": "agentfs-git-server-install",
    "csi.storage.k8s.io/provisioner-secret-namespace": NS,
    "csi.storage.k8s.io/node-publish-secret-name": "agentfs-home-${pv.name}",
    "csi.storage.k8s.io/node-publish-secret-namespace": NS,
}

failures = []


def check(what, got, want):
    if got == want:
        print(f"ok   {what}")
    else:
        failures.append(what)
        print(f"FAIL {what}:\n  got  {json.dumps(got, sort_keys=True)}\n  want {json.dumps(want, sort_keys=True)}")


def render(out, mode, values):
    path = os.path.join(out, f"{mode}.yaml")
    with open(os.path.join(out, f"{mode}.values.json"), "w", encoding="utf-8") as f:
        json.dump(values, f)
    text = subprocess.run(
        ["helm", "template", f"agentfs-remote-{NAME}", CHART, "--namespace", NS, "-f", f.name],
        check=True, capture_output=True, text=True,
    ).stdout
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    docs = [d for d in yaml.safe_load_all(text) if d]
    return {(d["kind"], d["metadata"]["name"]): d for d in docs}


def merged(**parts):
    values = json.loads(json.dumps(BASE))
    values.update(parts)
    return values


def check_grant(mode, objs):
    role = objs.get(("Role", OBJECT), {})
    check(f"{mode}: the Role lets read the remote object by name alone", role.get("rules"), [
        {"apiGroups": [""], "resources": ["secrets"], "resourceNames": [OBJECT], "verbs": ["get", "list", "watch"]},
    ])
    binding = objs.get(("RoleBinding", OBJECT), {})
    check(f"{mode}: the RoleBinding binds it to the node plugin's account",
          [binding.get("subjects"), binding.get("roleRef")],
          [[{"kind": "ServiceAccount", "name": "agentfs-csi-node", "namespace": NS}],
           {"kind": "Role", "name": OBJECT, "apiGroup": "rbac.authorization.k8s.io"}])
    check(f"{mode}: the grant outlives the Secret: kept on uninstall",
          [role.get("metadata", {}).get("annotations"), binding.get("metadata", {}).get("annotations")],
          [{"helm.sh/resource-policy": "keep"}] * 2)
    for key, obj in objs.items():
        if key[0] != "StorageClass":
            check(f"{mode}: {key[0]} {key[1]} is in the driver's namespace", obj["metadata"].get("namespace"), NS)


def check_class(mode, objs, patch_remote):
    name = f"agentfs-{NAME}"
    sc = objs.get(("StorageClass", name), {})
    parameters = {"homeRemote": "agentfs-server", "mirrors": NAME, **SECRET_PARAMETERS}
    if patch_remote is not None:
        parameters["patchRemote"] = patch_remote
    check(f"{mode}: the class is homed on the git server, mirrors the remote, patches from {patch_remote or 'the home'}",
          sc.get("parameters"), parameters)
    check(f"{mode}: the class's driver, reclaim and binding",
          [sc.get("provisioner"), sc.get("reclaimPolicy"), sc.get("volumeBindingMode"), sc.get("allowVolumeExpansion")],
          ["agentfs.mcurcio.github.io", "Delete", "WaitForFirstConsumer", False])


def unescape(text):
    # ESO's template engine renders {{ "{{" }} as {{.
    return text.replace('{{ "{{" }}', "{{")


def main():
    out = sys.argv[1]
    os.makedirs(out, exist_ok=True)

    plain_files = {**BASE["files"], "agentfsCredentials": CREDENTIALS}
    objs = render(out, "plain", merged(files=plain_files))
    check("plain: the remote object and its grant, nothing else", sorted(objs),
          sorted([("Secret", OBJECT), ("Role", OBJECT), ("RoleBinding", OBJECT)]))
    plain = objs[("Secret", OBJECT)]
    check("plain: the Secret's data is config, claimNamespaces and the files", plain.get("stringData"), {
        "config": CONFIG, "claimNamespaces": "team-a,team-b", "agentfsCAInfo": CA, "agentfsCredentials": CREDENTIALS,
    })
    check("plain: the Secret is Opaque", plain.get("type"), "Opaque")
    check_grant("plain", objs)

    for patch, want in [("home", None), ("mirror", NAME), ("none", "none")]:
        mode = f"class-{patch}"
        objs = render(out, mode, merged(files=plain_files, storageClass={"enabled": True, "patchRemote": patch}))
        check(f"{mode}: the remote object, its grant and the class", sorted(objs),
              sorted([("Secret", OBJECT), ("Role", OBJECT), ("RoleBinding", OBJECT), ("StorageClass", f"agentfs-{NAME}")]))
        check_class(mode, objs, want)
        check_grant(mode, objs)
    objs = render(out, "class-named", merged(files=plain_files, storageClass={
        "enabled": True, "name": "history", "volumeName": "{pvcNamespace}.{pvName}"}))
    check("class-named: the class's own name and volumeName",
          objs.get(("StorageClass", "history"), {}).get("parameters", {}).get("volumeName"), "{pvcNamespace}.{pvName}")

    for mode, extra in [("eso", {}), ("eso-class", {"storageClass": {"enabled": True}})]:
        objs = render(out, mode, merged(githubAppToken=APP, **extra))
        want = [("GithubAccessToken", OBJECT), ("ExternalSecret", OBJECT), ("Role", OBJECT), ("RoleBinding", OBJECT)]
        if extra:
            want.append(("StorageClass", f"agentfs-{NAME}"))
        check(f"{mode}: ESO's objects and the grant; no Secret of the chart's", sorted(objs), sorted(want))
        generator = objs[("GithubAccessToken", OBJECT)]
        check(f"{mode}: the generator's App, installation, repositories, permissions and key", generator["spec"], {
            "appID": "12345", "installID": "67890", "repositories": ["history"],
            "permissions": {"contents": "write"},
            "auth": {"privateKey": {"secretRef": {"name": "example-app-key", "key": "private-key.pem"}}},
        })
        es = objs[("ExternalSecret", OBJECT)]["spec"]
        check(f"{mode}: the ExternalSecret mints from the generator every 30m",
              [es.get("refreshPolicy"), es.get("refreshInterval"), es.get("dataFrom")],
              ["Periodic", "30m", [{"sourceRef": {"generatorRef": {
                  "apiVersion": "generators.external-secrets.io/v1alpha1", "kind": "GithubAccessToken", "name": OBJECT}}}]])
        target = es.get("target", {})
        check(f"{mode}: its target is the remote object, owned by ESO, Opaque",
              [target.get("name"), target.get("creationPolicy"), target.get("template", {}).get("type"),
               target.get("template", {}).get("engineVersion")],
              [OBJECT, "Owner", "Opaque", "v2"])
        data = dict(target.get("template", {}).get("data", {}))
        check(f"{mode}: the token's credential line is the one template",
              data.pop("agentfsCredentials", None), "username=x-access-token\npassword={{ .token }}\n")
        check(f"{mode}: the rest of the template is the plain Secret's data, its {{{{ escaped",
              {k: unescape(v) for k, v in data.items()},
              {k: v for k, v in plain["stringData"].items() if k != "agentfsCredentials"})
        check(f"{mode}: a {{{{ of the remote's own text is no template", "{{x}}" in data.get("agentfsCAInfo", ""), False)
        check_grant(mode, objs)

    for mode, permissions, want in [
        ("eso-perm-empty", {}, {"contents": "write"}),
        ("eso-perm-own", {"metadata": "read"}, {"metadata": "read"}),
    ]:
        objs = render(out, mode, merged(githubAppToken={**APP, "permissions": permissions}))
        check(f"{mode}: permissions {json.dumps(permissions)} give the token {json.dumps(want)}",
              objs[("GithubAccessToken", OBJECT)]["spec"].get("permissions"), want)

    if failures:
        sys.exit(f"{len(failures)} render checks failed: {', '.join(failures)}")
    print("helm-remote-chart: every render check passed")


if __name__ == "__main__":
    main()
