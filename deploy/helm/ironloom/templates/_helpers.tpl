{{- define "ironloom.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "ironloom.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- include "ironloom.name" . -}}
{{- end -}}
{{- end -}}

{{- define "ironloom.labels" -}}
app.kubernetes.io/name: {{ include "ironloom.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "ironloom.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "ironloom.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{- define "ironloom.postgresqlSecret" -}}
{{- default (printf "%s-postgresql" (include "ironloom.fullname" .)) .Values.postgresql.existingSecret -}}
{{- end -}}
{{- define "ironloom.databaseSecret" -}}
{{- if .Values.postgresql.enabled -}}
{{- include "ironloom.postgresqlSecret" . -}}
{{- else -}}
{{- required "database.existingSecret is required with external PostgreSQL" .Values.database.existingSecret -}}
{{- end -}}
{{- end -}}
{{- define "ironloom.databaseKey" -}}
{{- if .Values.postgresql.enabled -}}database-url{{- else -}}{{ .Values.database.urlKey }}{{- end -}}
{{- end -}}
{{- define "ironloom.openfgaDatabaseSecret" -}}
{{- if .Values.postgresql.enabled -}}{{ include "ironloom.postgresqlSecret" . }}
{{- else -}}{{ required "openfga.database.existingSecret is required with external PostgreSQL" .Values.openfga.database.existingSecret }}{{- end -}}
{{- end -}}
{{- define "ironloom.openfgaDatabaseKey" -}}
{{- if .Values.postgresql.enabled -}}openfga-database-url{{- else -}}{{ .Values.openfga.database.urlKey }}{{- end -}}
{{- end -}}
{{- define "ironloom.openfgaSecret" -}}
{{- default (printf "%s-openfga-auth" (include "ironloom.fullname" .)) .Values.openfga.existingSecret -}}
{{- end -}}
{{- define "ironloom.openfgaUrl" -}}
{{- if .Values.openfga.enabled -}}http://{{ include "ironloom.fullname" . }}-openfga:8080
{{- else -}}{{ required "openfga.url is required with external OpenFGA" .Values.openfga.url }}{{- end -}}
{{- end -}}

{{- define "ironloom.grantReaderSecret" -}}
{{- if and .Values.postgresql.enabled .Values.openfga.enabled -}}{{ include "ironloom.postgresqlSecret" . }}
{{- else -}}{{ required "openfga.grantReader.existingSecret is required for the actual external grant database" .Values.openfga.grantReader.existingSecret }}{{- end -}}
{{- end -}}
{{- define "ironloom.grantReaderKey" -}}
{{- if and .Values.postgresql.enabled .Values.openfga.enabled -}}grant-reader-url{{- else -}}{{ .Values.openfga.grantReader.urlKey }}{{- end -}}
{{- end -}}
