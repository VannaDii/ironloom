#!/usr/bin/env bash
set -euo pipefail

# The files in fixtures/sonarcloud are replies captured from SonarCloud. Cases that SonarCloud has
# not given us are made by changing one value in a captured reply.
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fixtures="${repo_root}/tests/scripts/fixtures/sonarcloud"
tmp_dir="$(mktemp -d)"
trap 'rm -rf "${tmp_dir}"' EXIT

fake_bin="${tmp_dir}/bin"
export REPLIES="${tmp_dir}/replies"
export REQUESTS="${tmp_dir}/requests"
report_task_file="${tmp_dir}/report-task.txt"
mkdir -p "${fake_bin}"

# Answers from ${REPLIES} and records each request. The newest results of main are always good, so a
# script that asks for them instead of its own analysis is caught.
cat >"${fake_bin}/curl" <<'FAKE_CURL'
#!/usr/bin/env bash
set -euo pipefail

output_file=""
url=""
query=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o) output_file="$2"; shift 2 ;;
    -w|-H) shift 2 ;;
    --data-urlencode) query+="${query:+&}$2"; shift 2 ;;
    http*) url="$1"; shift ;;
    *) shift ;;
  esac
done

path="${url#*/api/}"
echo "${path}?${query}" >>"${REQUESTS}"
case "${path}" in
  ce/task) reply="task" ;;
  qualitygates/project_status)
    reply="gate"
    if [[ "${query}" != analysisId=* ]]; then
      reply="gate_of_main"
    fi
    ;;
  qualitygates/list) reply="quality_gates" ;;
  measures/component) reply="measures" ;;
  project_analyses/search) reply="analyses" ;;
  *) echo "unexpected request ${path}?${query}" >&2; exit 2 ;;
esac
if [[ "${reply}" == "${FAIL_REPLY:-}" ]]; then
  echo '{"errors":[{"msg":"unavailable"}]}' >"${output_file}"
  printf '500'
  exit 0
fi
cp "${REPLIES}/${reply}.json" "${output_file}"
printf '200'
FAKE_CURL
chmod +x "${fake_bin}/curl"

export PATH="${fake_bin}:${PATH}"
export SONAR_TOKEN="test-token"
export SONAR_PROJECT_PROPERTIES="${repo_root}/sonar-project.properties"
export SONAR_REPORT_TASK_FILE="${report_task_file}"

prepare() {
  local kind="$1"
  local task_id

  rm -rf "${REPLIES}"
  mkdir "${REPLIES}"
  : >"${REQUESTS}"
  cp "${fixtures}/gate_pull_request_ok.json" "${REPLIES}/gate_of_main.json"
  cp "${fixtures}/quality_gates.json" "${REPLIES}/quality_gates.json"
  cp "${fixtures}/measures_main.json" "${REPLIES}/measures.json"
  cp "${fixtures}/analyses_main.json" "${REPLIES}/analyses.json"
  if [[ "${kind}" == "pull_request" ]]; then
    export SONAR_PULL_REQUEST="214"
    cp "${fixtures}/task_pull_request.json" "${REPLIES}/task.json"
    cp "${fixtures}/gate_pull_request_ok.json" "${REPLIES}/gate.json"
  else
    export SONAR_PULL_REQUEST=""
    cp "${fixtures}/task_main.json" "${REPLIES}/task.json"
    cp "${fixtures}/gate_main_none.json" "${REPLIES}/gate.json"
  fi
  task_id="$(jq -r '.task.id' "${REPLIES}/task.json")"
  echo "ceTaskId=${task_id}" >"${report_task_file}"
}

change() {
  local reply="$1"
  local edit="$2"

  jq "${edit}" "${REPLIES}/${reply}.json" >"${tmp_dir}/changed.json"
  if jq -e --slurpfile before "${REPLIES}/${reply}.json" '. == $before[0]' "${tmp_dir}/changed.json" >/dev/null; then
    echo "the edit '${edit}' changed nothing in ${reply}" >&2
    exit 1
  fi
  mv "${tmp_dir}/changed.json" "${REPLIES}/${reply}.json"
}

expect() {
  local wanted="$1"
  local case_name="$2"
  local text="$3"
  local result="pass"
  local output

  output="$("${repo_root}/scripts/sonarcloud-quality-gate-report.sh" 2>&1)" || result="fail"
  if [[ "${result}" != "${wanted}" ]] || ! grep -qF -- "${text}" <<<"${output}"; then
    echo "${case_name}: expected ${wanted} with '${text}', got ${result}:" >&2
    echo "${output}" >&2
    exit 1
  fi
}

expect_requests() {
  local case_name="$1"

  if ! diff <(cat) "${REQUESTS}" >&2; then
    echo "${case_name}: unexpected requests" >&2
    exit 1
  fi
}

# Pull requests: only the gate of the uploaded analysis counts.
pull_request_requests='ce/task?id=AaKrJq3IyUZ3_iBvREge
qualitygates/project_status?analysisId=66408b65-a359-43dc-beee-898dcf4ca117'

prepare pull_request
expect pass "pull request gate is OK" "new_coverage: status=OK actual=98.6 comparator=LT threshold=80"
expect_requests "pull request gate is OK" <<<"${pull_request_requests}"

prepare pull_request
cp "${fixtures}/gate_pull_request_error.json" "${REPLIES}/gate.json"
expect fail "pull request gate is ERROR while main is OK" "new_coverage: status=ERROR actual=0.0 comparator=LT threshold=80"
expect_requests "pull request gate is ERROR while main is OK" <<<"${pull_request_requests}"

prepare pull_request
cp "${fixtures}/gate_main_none.json" "${REPLIES}/gate.json"
expect fail "pull request without a gate" "no quality gate result for pull request 214"
expect_requests "pull request without a gate" <<<"${pull_request_requests}"

prepare pull_request
change gate '.projectStatus.status = "WARN"'
expect fail "unknown gate status" "Unexpected SonarCloud quality gate status: WARN"

prepare pull_request
change gate 'del(.projectStatus)'
expect fail "reply without a gate" "Unexpected SonarCloud quality gate status:"

prepare pull_request
change task '.task.pullRequest = "213"'
expect fail "analysis of another pull request" "SonarCloud analyzed pull request '213', but this run is for '214'"

prepare pull_request
cp "${fixtures}/task_main.json" "${REPLIES}/task.json"
expect fail "pull request uploaded as a branch" "SonarCloud analyzed pull request '', but this run is for '214'"

prepare pull_request
change task 'del(.task.analysisId)'
expect fail "task without an analysis" "SonarCloud analysis id is required"

prepare pull_request
change task '.task.status = "FAILED"'
expect fail "failed task" "ended with status FAILED"

prepare pull_request
rm "${report_task_file}"
expect fail "scan without a task" "is required"

prepare pull_request
FAIL_REPLY=gate expect fail "gate request fails" "Failed to read SonarCloud quality gate status; status 500"

# Branches: the branch's own gate counts. SonarCloud has none for main yet, so the organization's
# default gate is applied to the measures of the same analysis.
prepare main
expect pass "main without a gate meets the default gate" "new_coverage: status=OK actual=80.6 comparator=LT threshold=80 source=coverage"
expect_requests "main without a gate meets the default gate" <<'REQUESTS'
ce/task?id=AZ7YVvAW5jB-NvSW_Gxr
qualitygates/project_status?analysisId=fbd385cf-d96b-4ae7-9e99-11dd647767b3
qualitygates/list?organization=vannadii
measures/component?component=vannadii_ironloom&metricKeys=security_rating,reliability_rating,sqale_rating,coverage,duplicated_lines_density,security_hotspots_reviewed&branch=main
project_analyses/search?project=vannadii_ironloom&branch=main&ps=1
REQUESTS

prepare main
cp "${fixtures}/gate_pull_request_error.json" "${REPLIES}/gate.json"
expect fail "main has its own failing gate" "SonarCloud quality gate status: ERROR"

prepare main
change measures '(.component.measures[] | select(.metric == "coverage") | .value) = "77.5"'
expect fail "main misses the default gate" "new_coverage: status=ERROR actual=77.5"

prepare main
change measures '(.component.measures[] | select(.metric == "security_rating") | .value) = "n/a"'
expect fail "unreadable rating" "new_security_rating: status=ERROR actual=n/a"

prepare main
change measures 'del(.component.measures[] | select(.metric == "coverage"))'
expect fail "missing measure" "new_coverage: status=ERROR actual=missing"

prepare main
change quality_gates '(.qualitygates[0].conditions[] | select(.metric == "new_coverage") | .op) = "NEAR"'
expect fail "unknown comparison" "new_coverage: status=ERROR actual=80.6 comparator=NEAR"

prepare main
change quality_gates '(.qualitygates[0].conditions[] | select(.metric == "new_coverage") | .error) = "high"'
expect fail "unreadable limit" "new_coverage: status=ERROR actual=80.6 comparator=LT threshold=high"

prepare main
change quality_gates '.qualitygates[0].conditions = []'
expect fail "default gate without conditions" "SonarCloud quality gate metrics is required"

prepare main
change analyses '.analyses |= reverse'
expect fail "measures of a newer analysis" "not to this run's fbd385cf-d96b-4ae7-9e99-11dd647767b3"

for reply in quality_gates measures analyses; do
  prepare main
  FAIL_REPLY="${reply}" expect fail "${reply} request fails" "status 500"
done
