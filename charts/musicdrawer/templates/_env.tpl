{{- define "musicdrawer.env" -}}
{{- $host := .Values.server.bindHost }}
{{- if contains ":" $host }}
{{- $host = printf "[%s]" (trimAll "[]" $host) }}
{{- end -}}
- name: BIND_ADDR
  value: {{ printf "%s:%v" $host .Values.server.port | quote }}
- name: STATIC_DIR
  value: {{ .Values.server.staticDir | quote }}
- name: MUSIC_ROOT
  value: {{ .Values.music.mountPath | quote }}
- name: JOB_HISTORY_RETENTION_DAYS
  value: {{ .Values.server.jobHistoryRetentionDays | quote }}
- name: FILE_BUSY_TIMEOUT_MINUTES
  value: {{ .Values.server.fileBusyTimeoutMinutes | quote }}
- name: CLEANUP_GRACE_HOURS
  value: {{ .Values.server.cleanupGraceHours | quote }}
- name: SOURCE_CACHE_TTL_DAYS
  value: {{ .Values.server.sourceCacheTtlDays | quote }}
- name: DATABASE_URL
  {{- if eq .Values.database.type "postgresql" }}
  valueFrom:
    secretKeyRef:
      name: {{ .Values.database.postgresql.existingSecret | quote }}
      key: {{ .Values.database.postgresql.secretKey | quote }}
  {{- else }}
  value: {{ printf "sqlite://%s" (.Values.database.sqlite.path | urlquery | replace "+" "%20" | replace "%2F" "/") | quote }}
  {{- end }}
{{- with .Values.server.logFilter }}
- name: RUST_LOG
  value: {{ . | quote }}
{{- end }}
{{- $credentials := dict "acoustid" "ACOUSTID_API_KEY" "discogs" "DISCOGS_TOKEN" }}
{{- range $name, $provider := .Values.providers }}
{{- with $provider.baseUrl }}
- name: {{ $name | snakecase | upper }}_BASE_URL
  value: {{ . | quote }}
{{- end }}
{{- if $provider.existingSecret }}
- name: {{ index $credentials $name }}
  valueFrom:
    secretKeyRef:
      name: {{ $provider.existingSecret | quote }}
      key: {{ $provider.secretKey | quote }}
{{- if eq $name "acoustid" }}
- name: ACOUSTID_USER_KEY
  valueFrom:
    secretKeyRef:
      name: {{ $provider.existingSecret | quote }}
      key: {{ $provider.userSecretKey | quote }}
      optional: true
{{- end }}
{{- end }}
{{- end }}
{{- with .Values.extraEnv }}
{{ toYaml . }}
{{- end }}
{{- end }}
