{{/*
The driver is one per cluster: its name (agentfs.mcurcio.github.io) and
cluster-wide objects are fixed, so object names do not carry the release
name.
*/}}

{{- define "agentfs-csi.driverName" -}}
agentfs.mcurcio.github.io
{{- end }}

{{/* The labels of every object; pod templates carry only the selector. */}}
{{- define "agentfs-csi.labels" -}}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
app.kubernetes.io/part-of: agentfs
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- with .Chart.AppVersion }}
app.kubernetes.io/version: {{ . | trunc 63 | quote }}
{{- end }}
{{- end }}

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

{{- define "agentfs-csi.credentialsSecret" -}}
{{- .Values.credentials.existingSecret | default "agentfs-csi-credentials" }}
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

{{/*
A server-homed class's four secret parameters: the install login for
CreateVolume and DeleteVolume, and each volume's own login for NodePublish
(`agentfs-home-${pv.name}`, agentfs-csi's server_home::secret_name). The
admission policy agentfs-home-class requires them exactly.
*/}}
{{- define "agentfs-csi.homeSecretParameters" -}}
csi.storage.k8s.io/provisioner-secret-name: agentfs-git-server-install
csi.storage.k8s.io/provisioner-secret-namespace: {{ .Release.Namespace }}
csi.storage.k8s.io/node-publish-secret-name: agentfs-home-${pv.name}
csi.storage.k8s.io/node-publish-secret-namespace: {{ .Release.Namespace }}
{{- end }}

{{- define "agentfs-csi.serverImage" -}}
image: {{ include "agentfs-csi.image" (dict "image" .Values.server.image "tag" .Chart.AppVersion) }}
{{- with .Values.server.image.pullPolicy }}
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
