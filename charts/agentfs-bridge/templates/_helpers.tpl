{{/*
The files bridge of one volume (docs/bridge.md): agentfs-bridge in the
release's namespace, and the checks namespace it runs its checks in.
*/}}

{{/* The bridge's name: its Deployment's, ServiceAccount's and config's. */}}
{{- define "agentfs-bridge.name" -}}
{{ .Release.Name | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/* The account the bridge runs as, which the admission policy keys on. */}}
{{- define "agentfs-bridge.username" -}}
system:serviceaccount:{{ .Release.Namespace }}:{{ include "agentfs-bridge.name" . }}
{{- end }}

{{/* The account every check pod runs as, with no token. */}}
{{- define "agentfs-bridge.checkAccount" -}}
agentfs-check
{{- end }}

{{/* The bridge's image reference. */}}
{{- define "agentfs-bridge.image" -}}
{{- $tag := default .Chart.AppVersion .Values.image.tag -}}
{{- if .Values.image.digest -}}
{{ .Values.image.repository }}:{{ $tag }}@{{ .Values.image.digest }}
{{- else -}}
{{ .Values.image.repository }}:{{ $tag }}
{{- end }}
{{- end }}

{{/* A git config value, quoted: backslashes, quotes and newlines escaped. */}}
{{- define "agentfs-bridge.gitValue" -}}
"{{ . | toString | replace "\\" "\\\\" | replace "\"" "\\\"" | replace "\n" "\\n" }}"
{{- end }}

{{/* A CEL string literal of a value. */}}
{{- define "agentfs-bridge.cel" -}}
'{{ . | toString | replace "\\" "\\\\" | replace "'" "\\'" }}'
{{- end }}

{{/* Where the token and the CA are mounted. */}}
{{- define "agentfs-bridge.tokenFile" -}}
/var/run/agentfs-bridge/token/{{ .Values.forge.token.key }}
{{- end }}
{{- define "agentfs-bridge.caFile" -}}
/var/run/agentfs-bridge/ca/{{ .Values.forge.ca.key }}
{{- end }}

{{/*
What the schema cannot say, naming why: every required value, and the
images pinned by digest (the admission policies admit those two only).
*/}}
{{- define "agentfs-bridge.validate" -}}
{{- range $key, $value := dict "volume.name" .Values.volume.name "volume.pv" .Values.volume.pv "volume.claim" .Values.volume.claim "forge.repository" .Values.forge.repository "forge.branch" .Values.forge.branch "forge.approver" (toString .Values.forge.approver) "forge.app" .Values.forge.app "forge.token.secretName" .Values.forge.token.secretName "check.image" .Values.check.image "check.tarImage" .Values.check.tarImage "check.namespace" .Values.check.namespace }}
{{- if not $value }}
{{- fail (printf "%s is required (docs/bridge.md)" $key) }}
{{- end }}
{{- end }}
{{- range $key, $value := dict "check.image" .Values.check.image "check.tarImage" .Values.check.tarImage }}
{{- if not (contains "@sha256:" $value) }}
{{- fail (printf "%s: %s is not pinned by digest (@sha256:): the admission policies admit the two digests only" $key $value) }}
{{- end }}
{{- end }}
{{- if eq .Values.check.namespace .Release.Namespace }}
{{- fail "check.namespace: the checks need a namespace of their own, empty but for what this chart makes" }}
{{- end }}
{{- end }}
