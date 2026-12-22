{{/*
The one home of the values the agentfs-csi and agentfs-remote charts share
(docs/helm.md). The driver is one per cluster, so its name and the node
plugin's account are fixed: neither chart lets an operator rename them.
The git server's names are agentfs-csi's server_home's, held to it by
crates/agentfs-csi's server_names test.
*/}}

{{/* The CSI driver's name: every class's provisioner. */}}
{{- define "agentfs-common.driverName" -}}
agentfs.mcurcio.github.io
{{- end }}

{{/* The node plugin's ServiceAccount, which reads remote objects. */}}
{{- define "agentfs-common.nodeServiceAccount" -}}
agentfs-csi-node
{{- end }}

{{/* The remote name of the CSI chart's git server (a class's homeRemote). */}}
{{- define "agentfs-common.serverRemote" -}}
agentfs-server
{{- end }}

{{/* The git server's install login, which CreateVolume and DeleteVolume use. */}}
{{- define "agentfs-common.installSecret" -}}
agentfs-git-server-install
{{- end }}

{{/* Each volume's own login on the git server, which NodePublish uses. */}}
{{- define "agentfs-common.volumeSecret" -}}
agentfs-home-${pv.name}
{{- end }}

{{/*
A server-homed class's four secret parameters, in order, as a JSON list of
[key, value]: the install login for CreateVolume and DeleteVolume, and
each volume's own login for NodePublish, both in the release's namespace. The admission policy agentfs-home-class
requires them exactly.
*/}}
{{- define "agentfs-common.homeSecretPairs" -}}
{{- $ns := .Release.Namespace -}}
{{- list
  (list "csi.storage.k8s.io/provisioner-secret-name" (include "agentfs-common.installSecret" .))
  (list "csi.storage.k8s.io/provisioner-secret-namespace" $ns)
  (list "csi.storage.k8s.io/node-publish-secret-name" (include "agentfs-common.volumeSecret" .))
  (list "csi.storage.k8s.io/node-publish-secret-namespace" $ns)
  | toJson -}}
{{- end }}

{{/* The four secret parameters as a class's `parameters` lines. */}}
{{- define "agentfs-common.homeSecretParameters" -}}
{{- range $i, $pair := include "agentfs-common.homeSecretPairs" . | fromJsonArray }}
{{- if $i }}{{ "\n" }}{{ end }}{{ index $pair 0 }}: {{ index $pair 1 }}
{{- end }}
{{- end }}

{{/* The four secret parameters as a CEL map, for the admission policy. */}}
{{- define "agentfs-common.homeSecretParametersCel" -}}
{{- $entries := list }}
{{- range include "agentfs-common.homeSecretPairs" . | fromJsonArray }}
{{- $entries = append $entries (printf "'%s': '%s'" (index . 0) (index . 1)) }}
{{- end }}
{{- printf "{%s}" (join ", " $entries) }}
{{- end }}

{{/* The labels of every object either chart renders. */}}
{{- define "agentfs-common.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
app.kubernetes.io/part-of: agentfs
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- with .Chart.AppVersion }}
app.kubernetes.io/version: {{ . | trunc 63 | quote }}
{{- end }}
{{- end }}
