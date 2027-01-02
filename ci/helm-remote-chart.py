#!/usr/bin/env python3
"""Render tests of charts/agentfs-remote and of charts/agentfs-csi's shared
class (docs/helm.md, "How it is tested"): each mode rendered with helm and
checked object by object, field by field, then written to OUT/<mode>.yaml
for ci/helm-remote-chart.sh to validate against the Kubernetes and ESO
schemas with kubeconform.

  plain        the remote object (Secret) and its grant, nothing else;
  namespace    a remote named after a namespace with no claimNamespaces:
               its object admits that namespace alone;
  github-*     a repository on github.com, in each form of its URL, says the
               largest file and push GitHub takes, unless the values say one;
  branch       one claim's files branch, in keys of its own: the remote's
               section, which every volume reads, does not hold it;
  shared-*     charts/agentfs-csi's shared class (remoteClass) on the git
               server, mirroring the remote of the claim's namespace, its
               patch remote the home, that remote or none;
  eso          the GitHub App token: the generator and the ExternalSecret
               writing the whole remote object, no Secret of the chart's;
               its template's data is the plain Secret's, plus the token's
               credential line;
  eso-perm-*   the token's permissions: empty (contents write) and the
               user's own map alone, never merged with contents write.

Every mode's grant is kept on uninstall (helm.sh/resource-policy: keep),
so it outlives the Secret (docs/helm.md "Remotes").

Usage: helm-remote-chart.py OUT
"""

import base64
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


def render(out, mode, values, chart=CHART, release=f"agentfs-remote-{NAME}", only=()):
    path = os.path.join(out, f"{mode}.yaml")
    with open(os.path.join(out, f"{mode}.values.json"), "w", encoding="utf-8") as f:
        json.dump(values, f)
    show = [arg for template in only for arg in ("--show-only", template)]
    text = subprocess.run(
        ["helm", "template", release, chart, "--namespace", NS, "-f", f.name, *show],
        check=True, capture_output=True, text=True,
    ).stdout
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)
    docs = [d for d in yaml.safe_load_all(text) if d]
    for d in docs:
        if d["kind"] == "Secret" and "data" in d:
            d["data"] = {k: base64.b64decode(v).decode() for k, v in d["data"].items()}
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
        check(f"{mode}: {key[0]} {key[1]} is in the driver's namespace", obj["metadata"].get("namespace"), NS)


def check_shared_class(mode, objs, name, patch_remote):
    sc = objs.get(("StorageClass", name), {})
    parameters = {"homeRemote": "agentfs-server", "mirrors": "{pvcNamespace}", **SECRET_PARAMETERS}
    if patch_remote is not None:
        parameters["patchRemote"] = patch_remote
    check(f"{mode}: the class is homed on the git server, mirrors the claim's namespace's remote, "
          f"patches from {patch_remote or 'the home'}", sc.get("parameters"), parameters)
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
    check("plain: the Secret's data is config, claimNamespaces and the files", plain.get("data"), {
        "config": CONFIG, "claimNamespaces": "team-a,team-b", "agentfsCAInfo": CA, "agentfsCredentials": CREDENTIALS,
    })
    check("plain: the Secret is Opaque", plain.get("type"), "Opaque")
    check_grant("plain", objs)

    objs = render(out, "namespace", merged(name="team-a", claimNamespaces=[], files=plain_files))
    check("namespace: a remote named after a namespace admits that namespace alone",
          objs.get(("Secret", "agentfs-remote-team-a"), {}).get("data", {}).get("claimNamespaces"), "team-a")

    limits = {"agentfsmaxblobsize": "100000000", "agentfsmaxpushsize": "1500000000"}
    for mode, config, want in [
        ("github-https", {"url": "https://github.com/example/history.git"}, limits),
        ("github-login", {"url": "https://x-access-token@GitHub.com/example/history"}, limits),
        ("github-ssh", {"url": "ssh://git@ssh.github.com:443/example/history.git"}, limits),
        ("github-scp", {"url": "git@github.com:example/history.git"}, limits),
        ("github-push", {"url": "https://git.example.com/h.git", "pushurl": "https://github.com/example/h"}, limits),
        ("github-fetch", {"url": "https://github.com/example/h", "pushurl": "https://git.example.com/h.git"}, {}),
        ("github-number", {"url": "https://github.com/example/h", "agentfsMaxBlobSize": 50000000},
         {**limits, "agentfsmaxblobsize": "50000000"}),
        ("github-given", {"url": "https://github.com/example/history.git", "agentfsmaxblobsize": "50m"},
         {**limits, "agentfsmaxblobsize": "50m"}),
        ("github-given-push", {"url": "https://github.com/example/history.git", "agentfsmaxpushsize": "1g"},
         {**limits, "agentfsmaxpushsize": "1g"}),
        ("github-lookalike", {"url": "https://git.example.com/github.com/history.git"}, {}),
        ("github-other", {"url": "https://notgithub.com/example/history.git"}, {}),
    ]:
        objs = render(out, mode, {**BASE, "config": config, "files": {}})
        text = objs[("Secret", OBJECT)]["data"]["config"]
        got = [tuple(line.strip().split(" = ")) for line in text.splitlines() if "agentfsmax" in line.lower()]
        check(f"{mode}: what {config['url']} takes",
              sorted((key.lower(), value.strip('"')) for key, value in got), sorted(want.items()))

    branch = {"claim": "team-a/data", "branch": "main", "folder": 'a "b"', "check": "5m",
              "patterns": ["*", "!logs/", "\\#odd"], "githubEnvironment": "live site"}
    objs = render(out, "branch", merged(files=plain_files, filesBranch=branch))
    data = objs.get(("Secret", OBJECT), {}).get("data", {})
    check("branch: the files branch and its claim, in keys of their own", data, {
        **plain["data"], "filesBranchClaim": "team-a/data",
        "filesBranch": (f'[remote "{NAME}"]\n\tagentfsFilesBranch = "main"\n'
                        '\tagentfsFilesFolder = "a \\"b\\""\n\tagentfsFilesCheck = "5m"\n'
                        '\tagentfsFilesPattern = "*"\n\tagentfsFilesPattern = "!logs/"\n'
                        '\tagentfsFilesPattern = "\\\\#odd"\n'
                        '\tagentfsGithubEnvironment = "live site"\n'),
    })

    csi = {"server": {"enabled": True}}
    for patch, want in [("home", None), ("mirror", "{pvcNamespace}"), ("none", "none")]:
        mode = f"shared-{patch}"
        objs = render(out, mode, {**csi, "remoteClass": {"enabled": True, "patchRemote": patch}},
                      chart="charts/agentfs-csi", release="agentfs-csi", only=["templates/storageclasses.yaml"])
        check(f"{mode}: the shared class alone", sorted(objs), [("StorageClass", "agentfs-remote")])
        check_shared_class(mode, objs, "agentfs-remote", want)
    objs = render(out, "shared-named", {**csi, "remoteClass": {
        "enabled": True, "name": "history", "volumeName": "{pvcNamespace}.{pvName}"}},
        chart="charts/agentfs-csi", release="agentfs-csi", only=["templates/storageclasses.yaml"])
    check("shared-named: the class's own name and volumeName",
          objs.get(("StorageClass", "history"), {}).get("parameters", {}).get("volumeName"), "{pvcNamespace}.{pvName}")

    mode = "eso"
    objs = render(out, mode, merged(githubAppToken=APP))
    want = [("GithubAccessToken", OBJECT), ("ExternalSecret", OBJECT), ("Role", OBJECT), ("RoleBinding", OBJECT)]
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
          {k: v for k, v in plain["data"].items() if k != "agentfsCredentials"})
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
