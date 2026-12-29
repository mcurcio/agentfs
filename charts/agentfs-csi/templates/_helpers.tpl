{{/*
The driver is one per cluster: its name, its node plugin's account and the
labels are charts/agentfs-common's (agentfs-common.driverName,
agentfs-common.nodeServiceAccount, agentfs-common.labels), shared with
charts/agentfs-remote; cluster-wide objects are fixed, so object names do
not carry the release name.
*/}}

{{/* An image reference: (dict "image" <values> "tag" <default tag>). */}}
{{- define "agentfs-csi.image" -}}
{{- $tag := .image.tag | default .tag -}}
{{- .image.repository }}{{ with $tag }}:{{ . }}{{ end }}{{ with .image.digest }}@{{ . }}{{ end }}
{{- end }}

{{- define "agentfs-csi.agentfsImage" -}}
image: {{ include "agentfs-csi.image" (dict "image" .Values.image "tag" .Chart.AppVersion) }}
{{- with .Values.image.pullPolicy }}
imagePullPolicy: {{ . }}
{{- end }}
{{- end }}

{{- define "agentfs-csi.sidecarImage" -}}
image: {{ include "agentfs-csi.image" (dict "image" .image "tag" "") }}
{{- end }}

{{/*
The chart's git server as the home of remote-backed volumes, for the node
plugins: its URL (homeServer.url, else the chart's own Service with
server.enabled, else empty: no server home). Its names, each built in one
place in agentfs-csi's server_home, are matched by ci/e2e-chart-server.sh
and agentfs-repo's chart tests.
*/}}
{{- define "agentfs-csi.homeServerUrl" -}}
{{- if .Values.homeServer.url -}}
{{- .Values.homeServer.url -}}
{{- else if .Values.server.enabled -}}
{{- printf "https://agentfs-git-server.%s.svc:%v" .Release.Namespace .Values.server.service.port -}}
{{- end -}}
{{- end }}

{{/* The DNS names of the server's certificate: the Service's, then extraNames. */}}
{{- define "agentfs-csi.serverNames" -}}
{{- $ns := .Release.Namespace -}}
{{- $names := list "agentfs-git-server" (printf "agentfs-git-server.%s" $ns) (printf "agentfs-git-server.%s.svc" $ns) (printf "agentfs-git-server.%s.svc.cluster.local" $ns) -}}
{{- concat $names .Values.server.tls.extraNames | toJson -}}
{{- end }}

{{/* The Secret the server serves its certificate from, when not the setup's. */}}
{{- define "agentfs-csi.serverTlsSecret" -}}
{{- if .Values.server.tls.existingSecret -}}
{{- .Values.server.tls.existingSecret -}}
{{- else if .Values.server.tls.certManager.issuerRef -}}
agentfs-git-server-tls
{{- end -}}
{{- end }}

{{- define "agentfs-csi.serverImage" -}}
image: {{ include "agentfs-csi.image" (dict "image" .Values.server.image "tag" .Chart.AppVersion) }}
{{- with .Values.server.image.pullPolicy }}
imagePullPolicy: {{ . }}
{{- end }}
{{- end }}

{{/*
The agentfs image of the git server's pod (its setup and admin containers):
the driver's, or the release server.agentfsImage keeps it on while the
driver moves (docs/helm.md "Keeping the git server on its release").
*/}}
{{- define "agentfs-csi.serverAgentfsImage" -}}
{{- $own := .Values.server.agentfsImage -}}
{{- if or $own.tag $own.digest -}}
{{- if not $own.tag }}
{{- fail "server.agentfsImage.digest: set server.agentfsImage.tag too, or the tag follows the chart and each release restarts the git server (docs/helm.md)" }}
{{- end }}
{{- if ne $own.tag .Values.server.image.tag }}
{{- fail "server.agentfsImage.tag: set server.image.tag to the same release: the git server's two images are of one release (docs/helm.md)" }}
{{- end }}
{{- else if and .Values.server.image.tag (ne .Values.server.image.tag (.Values.image.tag | default .Chart.AppVersion)) }}
{{- fail "server.image.tag: it is not the driver's release, so set server.agentfsImage.tag to it too: the git server's two images are of one release (docs/helm.md)" }}
{{- end -}}
{{- $image := ternary (dict "repository" .Values.image.repository "tag" $own.tag "digest" $own.digest) .Values.image (ne $own.tag "") -}}
image: {{ include "agentfs-csi.image" (dict "image" $image "tag" .Chart.AppVersion) }}
{{- with .Values.image.pullPolicy }}
imagePullPolicy: {{ . }}
{{- end }}
{{- end }}

{{/* The git server's containers: non-root, a read-only root filesystem. */}}
{{- define "agentfs-csi.serverSecurityContext" -}}
securityContext:
  allowPrivilegeEscalation: false
  capabilities: { drop: [ALL] }
  readOnlyRootFilesystem: true
{{- end }}

{{/* A pod's projected API token, mounted only into the containers that call the API server. */}}
{{- define "agentfs-csi.apiTokenVolume" -}}
- name: api-token
  projected:
    sources:
      - serviceAccountToken: { path: token, expirationSeconds: 3600 }
      - configMap:
          name: kube-root-ca.crt
          items: [{ key: ca.crt, path: ca.crt }]
      - downwardAPI:
          items:
            - path: namespace
              fieldRef: { fieldPath: metadata.namespace }
{{- end }}

{{/* The CSI sidecars' container security context. */}}
{{- define "agentfs-csi.sidecarSecurityContext" -}}
securityContext:
  # Root (with no capabilities) to reach agentfs-csi's socket, which is
  # root's and mode 0660.
  runAsUser: 0
  allowPrivilegeEscalation: false
  capabilities: { drop: [ALL] }
  readOnlyRootFilesystem: true
  seccompProfile: { type: RuntimeDefault }
{{- end }}

{{/* The namespace of volumes' own disks; empty, no volume gets one. */}}
{{- define "agentfs-csi.disksNamespace" -}}
{{- if .Values.disks.enabled }}{{ .Values.disks.namespace }}{{ end }}
{{- end }}
