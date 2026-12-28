#!/bin/sh
# Shared POSIX sh helpers for fnpack/cmd/{install,config}_callback.

log() {
    printf '%s\n' "$*" >> "$LOG_FILE" 2>/dev/null || true
}

normalize_bool() {
    case "$1" in
        1|true|TRUE|True|yes|YES|Yes|on|ON|On) printf '1' ;;
        0|false|FALSE|False|no|NO|No|off|OFF|Off) printf '0' ;;
        *) return 1 ;;
    esac
}

normalize_provider() {
    case "$1" in
        auto|openvino|cuda|cpu) printf '%s' "$1" ;;
        *) return 1 ;;
    esac
}

is_nonneg_int() {
    case "$1" in
        ""|*[!0-9]*) return 1 ;;
        ???????????*) return 1 ;;
        *) return 0 ;;
    esac
}

resolve_runtime_data_dir() {
    if [ -n "${DATA_DIR:-}" ]; then
        printf '%s' "$DATA_DIR"
        return 0
    fi
    tmp_paths="${TRIM_DATA_SHARE_PATHS:-}"
    data_share_root="${tmp_paths%%:*}"
    if [ -n "$data_share_root" ]; then
        printf '%s/data' "$data_share_root"
        return 0
    fi
    if [ -d "/var/apps/${APP_NAME}/shares/gallery" ]; then
        printf '%s/data' "/var/apps/${APP_NAME}/shares/gallery"
        return 0
    fi
    if [ -n "${TRIM_PKGVAR:-}" ]; then
        printf '%s/data' "$TRIM_PKGVAR"
        return 0
    fi
    return 1
}

write_wizard_runtime_env() {
    mode="${CALLBACK_MODE:-config}"
    w_char_enabled="${wizard_character_recognition_enabled:-}"
    w_char_provider="${wizard_character_recognition_provider:-}"
    w_ort_auto_download="${wizard_onnxruntime_auto_download:-}"
    w_idle_timeout="${wizard_character_model_idle_timeout:-}"
    w_scan_interval="${wizard_scan_interval:-}"
    w_backup_retention="${wizard_db_backup_retention:-}"
    w_hash_max_mbps="${wizard_hash_max_mbps:-}"

    if [ -z "$w_char_enabled" ] && [ -z "$w_char_provider" ] && [ -z "$w_ort_auto_download" ] && \
       [ -z "$w_idle_timeout" ] && [ -z "$w_scan_interval" ] && [ -z "$w_backup_retention" ] && \
       [ -z "$w_hash_max_mbps" ]; then
        if [ "$mode" = "config" ]; then
            log "Gallery config callback: no wizard parameters supplied; leaving runtime.env unchanged."
        fi
        return 0
    fi

    runtime_data_dir="$(resolve_runtime_data_dir || true)"
    if [ -z "$runtime_data_dir" ]; then
        log "Gallery ${mode} callback skipped: runtime data directory is unavailable."
        return 0
    fi
    runtime_env_file="${runtime_data_dir}/runtime.env"
    if [ -L "$runtime_env_file" ]; then
        log "Gallery ${mode} aborted: refusing to overwrite symlink runtime.env: $runtime_env_file"
        return 1
    fi

    cfg_char_enabled="1"
    cfg_char_provider="auto"
    cfg_ort_auto_download="1"
    cfg_idle_timeout="600"
    cfg_scan_interval="21600"
    cfg_backup_retention="8"
    cfg_hash_max_mbps="0"

    if [ -f "$runtime_env_file" ] && [ ! -L "$runtime_env_file" ] && [ -r "$runtime_env_file" ]; then
        cr="$(printf '\r')"
        while IFS= read -r raw_line || [ -n "$raw_line" ]; do
            line="${raw_line%$cr}"
            case "$line" in
                ""|\#*) continue ;;
                *=*) ;;
                *) continue ;;
            esac
            key="${line%%=*}"
            val="${line#*=}"
            case "$key" in
                CHARACTER_RECOGNITION_ENABLED)
                    parsed="$(normalize_bool "$val" || true)"
                    [ -n "$parsed" ] && cfg_char_enabled="$parsed"
                    ;;
                CHARACTER_RECOGNITION_PROVIDER)
                    parsed="$(normalize_provider "$val" || true)"
                    [ -n "$parsed" ] && cfg_char_provider="$parsed"
                    ;;
                ONNXRUNTIME_AUTO_DOWNLOAD)
                    parsed="$(normalize_bool "$val" || true)"
                    [ -n "$parsed" ] && cfg_ort_auto_download="$parsed"
                    ;;
                CHARACTER_MODEL_IDLE_TIMEOUT_SECONDS)
                    is_nonneg_int "$val" && cfg_idle_timeout="$val"
                    ;;
                SCAN_INTERVAL)
                    is_nonneg_int "$val" && cfg_scan_interval="$val"
                    ;;
                DB_BACKUP_RETENTION)
                    is_nonneg_int "$val" && cfg_backup_retention="$val"
                    ;;
                HASH_MAX_MBPS)
                    is_nonneg_int "$val" && cfg_hash_max_mbps="$val"
                    ;;
            esac
        done < "$runtime_env_file"
    fi

    if [ -n "$w_char_enabled" ]; then
        if ! cfg_char_enabled="$(normalize_bool "$w_char_enabled")"; then
            log "Gallery ${mode} aborted: invalid wizard_character_recognition_enabled value."
            return 1
        fi
    fi
    if [ -n "$w_char_provider" ]; then
        if ! cfg_char_provider="$(normalize_provider "$w_char_provider")"; then
            log "Gallery ${mode} aborted: invalid wizard_character_recognition_provider value (expected auto|openvino|cuda|cpu)."
            return 1
        fi
    fi
    if [ -n "$w_ort_auto_download" ]; then
        if ! cfg_ort_auto_download="$(normalize_bool "$w_ort_auto_download")"; then
            log "Gallery ${mode} aborted: invalid wizard_onnxruntime_auto_download value."
            return 1
        fi
    fi
    if [ -n "$w_idle_timeout" ]; then
        if ! is_nonneg_int "$w_idle_timeout"; then
            log "Gallery ${mode} aborted: invalid wizard_character_model_idle_timeout value (expected non-negative integer)."
            return 1
        fi
        cfg_idle_timeout="$w_idle_timeout"
    fi
    if [ -n "$w_scan_interval" ]; then
        if ! is_nonneg_int "$w_scan_interval"; then
            log "Gallery ${mode} aborted: invalid wizard_scan_interval value (expected non-negative integer)."
            return 1
        fi
        cfg_scan_interval="$w_scan_interval"
    fi
    if [ -n "$w_backup_retention" ]; then
        if ! is_nonneg_int "$w_backup_retention"; then
            log "Gallery ${mode} aborted: invalid wizard_db_backup_retention value (expected non-negative integer)."
            return 1
        fi
        cfg_backup_retention="$w_backup_retention"
    fi
    if [ -n "$w_hash_max_mbps" ]; then
        if ! is_nonneg_int "$w_hash_max_mbps"; then
            log "Gallery ${mode} aborted: invalid wizard_hash_max_mbps value (expected non-negative integer)."
            return 1
        fi
        cfg_hash_max_mbps="$w_hash_max_mbps"
    fi

    if ! mkdir -p "$runtime_data_dir"; then
        log "Gallery ${mode} aborted: unable to create runtime data directory: $runtime_data_dir"
        return 1
    fi

    tmp_file="${runtime_data_dir}/.runtime.env.tmp.$$"
    rm -f "$tmp_file" 2>/dev/null || true
    if ! (
        umask 022
        {
            printf '# Managed by Gallery fnOS wizard\n'
            printf 'CHARACTER_RECOGNITION_ENABLED=%s\n' "$cfg_char_enabled"
            printf 'CHARACTER_RECOGNITION_PROVIDER=%s\n' "$cfg_char_provider"
            printf 'ONNXRUNTIME_AUTO_DOWNLOAD=%s\n' "$cfg_ort_auto_download"
            printf 'CHARACTER_MODEL_IDLE_TIMEOUT_SECONDS=%s\n' "$cfg_idle_timeout"
            printf 'SCAN_INTERVAL=%s\n' "$cfg_scan_interval"
            printf 'DB_BACKUP_RETENTION=%s\n' "$cfg_backup_retention"
            printf 'HASH_MAX_MBPS=%s\n' "$cfg_hash_max_mbps"
        } > "$tmp_file"
    ); then
        rm -f "$tmp_file" 2>/dev/null || true
        log "Gallery ${mode} aborted: unable to stage runtime.env: $tmp_file"
        return 1
    fi

    chmod 644 "$tmp_file" 2>/dev/null || true
    if [ "${TRIM_RUN_USERNAME:-}" = "root" ] || [ "$(id -u 2>/dev/null || echo 1)" = "0" ]; then
        if id "$APP_USER" >/dev/null 2>&1; then
            chown "$APP_USER" "$tmp_file" 2>/dev/null || true
        fi
    fi

    if ! mv -f "$tmp_file" "$runtime_env_file"; then
        rm -f "$tmp_file" 2>/dev/null || true
        log "Gallery ${mode} aborted: unable to move staged runtime.env into place: $runtime_env_file"
        return 1
    fi
    log "Gallery wizard config written to $runtime_env_file"
    return 0
}
