#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "用法: android-gradle.sh <GradleTask> [gradle args...]" >&2
    exit 1
fi
gradle_task="$1"
shift

resolve_java_home() {
    local candidate version major
    local version_pattern='version "([0-9]+)[."]'
    # Android Studio 自带的 JBR 也可能比 Gradle 支持的版本更新.
    for candidate in \
        "${JAVA_HOME:-}" \
        "/Applications/Android Studio.app/Contents/jbr/Contents/Home" \
        "$HOME/Applications/Android Studio.app/Contents/jbr/Contents/Home" \
        /opt/homebrew/opt/openjdk@{21,17} \
        /usr/local/opt/openjdk@{21,17}
    do
        [[ -n "$candidate" && -x "$candidate/bin/java" ]] || continue
        version="$("$candidate/bin/java" -version 2>&1)" || continue
        [[ "$version" =~ $version_pattern ]] || continue
        major="${BASH_REMATCH[1]}"
        if (( major >= 17 && major <= 23 )); then
            echo "$candidate"
            return
        fi
    done
    return 1
}

if ! JAVA_HOME="$(resolve_java_home)"; then
    echo "未找到兼容的 JDK (17-23), 请设置 JAVA_HOME" >&2
    exit 1
fi
export JAVA_HOME

if [[ -z "${ANDROID_HOME:-}" ]]; then
    for root in "$HOME/Android/Sdk" "$HOME/Library/Android/sdk"; do
        if [[ -d "$root" ]]; then
            export ANDROID_HOME="$root"
            break
        fi
    done
fi
if [[ -z "${ANDROID_HOME:-}" || ! -d "$ANDROID_HOME" ]]; then
    echo "ANDROID_HOME 未设置, 且未在默认位置找到 Android SDK" >&2
    exit 1
fi

cd "$(dirname "$0")/../android"
./gradlew "$gradle_task" "$@"
