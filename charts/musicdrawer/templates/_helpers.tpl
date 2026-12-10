{{- define "musicdrawer.selectorLabels" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name | quote }}
{{- end }}

{{- define "musicdrawer.labels" -}}
{{ include "musicdrawer.selectorLabels" . }}
app.kubernetes.io/managed-by: {{ .Release.Service | quote }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" | quote }}
{{- end }}

{{- define "musicdrawer.musicClaim" -}}
{{ default (printf "%s-music" .Release.Name) .Values.music.existingClaim }}
{{- end }}

{{- define "musicdrawer.dataClaim" -}}
{{ default (printf "%s-data" .Release.Name) .Values.database.sqlite.existingClaim }}
{{- end }}

{{- define "musicdrawer.validate" -}}
{{- $music := .Values.music -}}
{{- if eq $music.create (ne $music.existingClaim "") -}}
  {{- fail "Choose exactly one music volume: set music.existingClaim, or set music.create=true and music.size." -}}
{{- end -}}
{{- if and $music.create (empty $music.size) -}}
  {{- fail "Set music.size when music.create=true." -}}
{{- end -}}
{{- if or (hasPrefix "/" $music.subPath) (has ".." (splitList "/" $music.subPath)) -}}
  {{- fail "music.subPath must be relative to the music volume and cannot contain a '..' path component." -}}
{{- end -}}
{{- if eq .Values.database.type "sqlite" -}}
  {{- $path := .Values.database.sqlite.path -}}
  {{- if or (ne $path (clean $path)) (eq (dir $path) "/") -}}
    {{- fail "database.sqlite.path must name a file in a dedicated volume directory, for example /data/musicdrawer.db." -}}
  {{- end -}}
  {{- if eq (dir $path) (clean $music.mountPath) -}}
    {{- fail "The SQLite and music volumes must have separate mount paths." -}}
  {{- end -}}
{{- end -}}
{{- if and (eq .Values.database.type "postgresql") (empty .Values.database.postgresql.existingSecret) -}}
  {{- fail "Set database.postgresql.existingSecret to the Secret containing the PostgreSQL connection URL." -}}
{{- end -}}
{{- if and .Values.ingress.enabled (empty .Values.ingress.hosts) -}}
  {{- fail "Set ingress.hosts when enabling Ingress." -}}
{{- end -}}
{{- if and .Values.httpRoute.enabled (empty .Values.httpRoute.parentRefs) -}}
  {{- fail "Set httpRoute.parentRefs to an existing Gateway when enabling HTTPRoute." -}}
{{- end -}}
{{- end }}
