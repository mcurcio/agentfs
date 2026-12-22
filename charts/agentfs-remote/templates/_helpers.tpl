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
reserved name; a credential file beside the minted token (two writers of
one key); and, since git config keys are
case-insensitive, a file key, agentfsSshAgent and agentfsRootBranch
refused in `config` in any letter case (docs/runbooks/remote-objects.md).
*/}}
{{- define "agentfs-remote.validate" -}}
{{- if eq .Values.name (include "agentfs-common.serverRemote" .) }}
{{- fail (printf "name: %s is the driver's git server's name: give the remote another (docs/runbooks/remote-objects.md)" .Values.name) }}
{{- end }}
{{- $fileKeys := dict "agentfscredentials" "agentfsCredentials" "agentfscainfo" "agentfsCAInfo" "agentfssshkey" "agentfsSshKey" "agentfssshkeypassphrase" "agentfsSshKeyPassphrase" "agentfsknownhosts" "agentfsKnownHosts" "agentfslfscredentials" "agentfsLfsCredentials" }}
{{- if and .Values.githubAppToken.enabled (hasKey .Values.files "agentfsCredentials") }}
{{- fail "files.agentfsCredentials: with githubAppToken.enabled the credential is the minted token, which ESO writes: give no credential file" }}
{{- end }}
{{- range $key := keys .Values.config }}
{{- if eq (lower $key) "agentfsrootbranch" }}
{{- fail "config.agentfsRootBranch: a volume's history is never published on a remote of the CSI driver (docs/runbooks/remote-objects.md)" }}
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
The remote object's data, as a dict: `config`, the one [remote "<name>"]
section, its keys sorted and each value quoted; `claimNamespaces`,
comma-separated; and each file's contents under its key.
*/}}
{{- define "agentfs-remote.data" -}}
{{- include "agentfs-remote.validate" . }}
{{- $text := printf "[remote %q]\n" .Values.name }}
{{- range $key := keys .Values.config | sortAlpha }}
{{- $value := index $.Values.config $key | toString | replace "\\" "\\\\" | replace "\"" "\\\"" }}
{{- $text = printf "%s\t%s = \"%s\"\n" $text $key $value }}
{{- end }}
{{- $data := dict "config" $text "claimNamespaces" (join "," .Values.claimNamespaces) }}
{{- range $key, $value := .Values.files }}
{{- $_ := set $data $key $value }}
{{- end }}
{{- toYaml $data }}
{{- end }}
