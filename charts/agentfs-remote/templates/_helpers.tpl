{{/*
One remote of the agentfs CSI driver (docs/csi.md "Remotes and
credentials"): its remote object, the Secret agentfs-remote-<name> in the
driver's namespace (the release's), and its grant. This chart is the one
home of both; the CSI chart renders neither.
*/}}

{{/* The remote object's name, also its grant's and its ESO objects'. */}}
{{- define "agentfs-remote.objectName" -}}
agentfs-remote-{{ .Values.name }}
{{- end }}

{{/*
What the driver refuses and the schema cannot say, naming why: the
reserved names (agentfs-server, none); a credential file beside the minted token (two writers of
one key); and, since git config keys are
case-insensitive, a file key, agentfsSshAgent, agentfsRootBranch and a
files branch's keys refused in `config` in any letter case (docs/runbooks/remote-objects.md).
*/}}
{{- define "agentfs-remote.validate" -}}
{{- if eq .Values.name (include "agentfs-common.serverRemote" .) }}
{{- fail (printf "name: %s is the driver's git server's name: give the remote another (docs/runbooks/remote-objects.md)" .Values.name) }}
{{- end }}
{{- if eq .Values.name "none" }}
{{- fail "name: none is patchRemote's value for no patch remote, so no remote may carry it: give the remote another (docs/runbooks/remote-objects.md)" }}
{{- end }}
{{- $fileKeys := dict "agentfscredentials" "agentfsCredentials" "agentfscainfo" "agentfsCAInfo" "agentfssshkey" "agentfsSshKey" "agentfssshkeypassphrase" "agentfsSshKeyPassphrase" "agentfsknownhosts" "agentfsKnownHosts" "agentfslfscredentials" "agentfsLfsCredentials" }}
{{- if and .Values.githubAppToken.enabled (hasKey .Values.files "agentfsCredentials") }}
{{- fail "files.agentfsCredentials: with githubAppToken.enabled the credential is the minted token, which ESO writes: give no credential file" }}
{{- end }}
{{- range $key := keys .Values.config }}
{{- if eq (lower $key) "agentfsrootbranch" }}
{{- fail "config.agentfsRootBranch: a volume's history is never published on a remote of the CSI driver (docs/runbooks/remote-objects.md)" }}
{{- end }}
{{- if or (hasPrefix "agentfsfiles" (lower $key)) (eq "agentfsgithubenvironment" (lower $key)) }}
{{- fail (printf "config.%s: a files branch shows one volume, and a remote serves many: give it as filesBranch, with the claim it is for (docs/runbooks/remote-objects.md)" $key) }}
{{- end }}
{{- if hasKey $fileKeys (lower $key) }}
{{- fail (printf "config.%s: a path is not a remote object's: give the file's contents as files.%s (docs/runbooks/remote-objects.md)" $key (get $fileKeys (lower $key))) }}
{{- end }}
{{- if eq (lower $key) "agentfssshagent" }}
{{- fail (printf "config.%s: no SSH agent socket comes from a Secret: give the key itself as files.agentfsSshKey (docs/runbooks/remote-objects.md)" $key) }}
{{- end }}
{{- end }}
{{- end }}

{{/*
One key of the remote's section, its value quoted. A whole number is
written in digits: Helm reads one in a values file as a float, which prints
as `1e+08`.
*/}}
{{- define "agentfs-remote.line" -}}
{{- $value := .value }}
{{- if and (kindIs "float64" $value) (eq (floor $value) $value) }}
{{- $value = printf "%.0f" $value }}
{{- end }}
{{- printf "\t%s = \"%s\"\n" .key ($value | toString | replace "\\" "\\\\" | replace "\"" "\\\"") }}
{{- end }}

{{/*
The namespaces whose claims may use the remote, comma-separated:
`claimNamespaces`, or, empty, the namespace named `name` alone, the remote
the CSI chart's shared class (remoteClass) picks for that namespace's
claims. Such a name must be a namespace's: a DNS label.
*/}}
{{- define "agentfs-remote.claimNamespaces" -}}
{{- if .Values.claimNamespaces }}
{{- join "," .Values.claimNamespaces }}
{{- else }}
{{- if not (regexMatch "^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?$" .Values.name) }}
{{- fail (printf "claimNamespaces: empty admits the namespace named %s, which is no namespace's name (lowercase letters, digits and '-', at most 63): name the namespaces (docs/runbooks/remote-objects.md)" .Values.name) }}
{{- end }}
{{- .Values.name }}
{{- end }}
{{- end }}

{{/*
What a repository on github.com that the remote is pushed to (its `pushurl`,
else its `url`) takes, as YAML: each limit's key and value, those `config`
gives in any letter case left out; nothing for any other host. GitHub refuses
a push that holds a file over 100 MiB, for good once the file is in history,
and one over 2 GB (docs/remotes.md, "A remote's largest file" and "A remote's
largest push").
*/}}
{{- define "agentfs-remote.limits" -}}
{{- $config := dict }}
{{- range $key, $value := .Values.config }}
{{- $_ := set $config (lower $key) (toString $value) }}
{{- end }}
{{- $pushed := get $config "pushurl" | default (get $config "url") | lower }}
{{- if regexMatch "^([a-z+]+://)?([^/@]*@)?((www|ssh)\\.)?github\\.com[:/]" $pushed }}
{{- range $key, $value := dict "agentfsMaxBlobSize" "100000000" "agentfsMaxPushSize" "1500000000" }}
{{- if not (hasKey $config (lower $key)) }}
{{ $key }}: {{ $value | quote }}
{{- end }}
{{- end }}
{{- end }}
{{- end }}

{{/*
The remote object's data, as a dict: `config`, the one [remote "<name>"]
section, its keys sorted and each value quoted; `claimNamespaces`,
comma-separated; each file's contents under its key; and, with
filesBranch.claim, `filesBranchClaim` and `filesBranch`, a section of its
own.
*/}}
{{- define "agentfs-remote.data" -}}
{{- include "agentfs-remote.validate" . }}
{{- $text := printf "[remote %q]\n" .Values.name }}
{{- $config := deepCopy .Values.config }}
{{- range $key, $value := include "agentfs-remote.limits" . | fromYaml }}
{{- $_ := set $config $key $value }}
{{- end }}
{{- range $key := keys $config | sortAlpha }}
{{- $text = print $text (include "agentfs-remote.line" (dict "key" $key "value" (index $config $key))) }}
{{- end }}
{{- $data := dict "config" $text "claimNamespaces" (include "agentfs-remote.claimNamespaces" .) }}
{{- range $key, $value := .Values.files }}
{{- $_ := set $data $key $value }}
{{- end }}
{{- with .Values.filesBranch }}
{{- if .claim }}
{{- $branch := printf "[remote %q]\n" $.Values.name }}
{{- $branch = print $branch (include "agentfs-remote.line" (dict "key" "agentfsFilesBranch" "value" .branch)) }}
{{- $branch = print $branch (include "agentfs-remote.line" (dict "key" "agentfsFilesFolder" "value" .folder)) }}
{{- if .check }}
{{- $branch = print $branch (include "agentfs-remote.line" (dict "key" "agentfsFilesCheck" "value" .check)) }}
{{- end }}
{{- range .patterns }}
{{- $branch = print $branch (include "agentfs-remote.line" (dict "key" "agentfsFilesPattern" "value" .)) }}
{{- end }}
{{- if .githubEnvironment }}
{{- $branch = print $branch (include "agentfs-remote.line" (dict "key" "agentfsGithubEnvironment" "value" .githubEnvironment)) }}
{{- end }}
{{- $_ := set $data "filesBranchClaim" .claim }}
{{- $_ := set $data "filesBranch" $branch }}
{{- end }}
{{- end }}
{{- toYaml $data }}
{{- end }}
