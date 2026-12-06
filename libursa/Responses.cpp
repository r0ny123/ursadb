#include "Responses.h"

#include <cstdint>

#include "Version.h"

// Returns the length of the valid UTF-8 sequence at `pos`, or 0 if the bytes
// there are not valid UTF-8 (including overlong forms and surrogates).
static size_t utf8_sequence_length(const std::string &s, size_t pos) {
    auto byte = [&](size_t i) -> uint8_t {
        return i < s.size() ? static_cast<uint8_t>(s[i]) : 0;
    };
    auto cont = [&](size_t i, uint8_t lo, uint8_t hi) {
        return byte(i) >= lo && byte(i) <= hi;
    };
    uint8_t b0 = byte(pos);
    if (b0 < 0x80) {
        return 1;
    }
    if (b0 >= 0xC2 && b0 <= 0xDF) {
        return cont(pos + 1, 0x80, 0xBF) ? 2 : 0;
    }
    if (b0 >= 0xE0 && b0 <= 0xEF) {
        uint8_t lo = b0 == 0xE0 ? 0xA0 : 0x80;
        uint8_t hi = b0 == 0xED ? 0x9F : 0xBF;
        return cont(pos + 1, lo, hi) && cont(pos + 2, 0x80, 0xBF) ? 3 : 0;
    }
    if (b0 >= 0xF0 && b0 <= 0xF4) {
        uint8_t lo = b0 == 0xF0 ? 0x90 : 0x80;
        uint8_t hi = b0 == 0xF4 ? 0x8F : 0xBF;
        return cont(pos + 1, lo, hi) && cont(pos + 2, 0x80, 0xBF) &&
                       cont(pos + 3, 0x80, 0xBF)
                   ? 4
                   : 0;
    }
    return 0;
}

static bool is_valid_utf8(const std::string &s) {
    for (size_t pos = 0; pos < s.size();) {
        size_t len = utf8_sequence_length(s, pos);
        if (len == 0) {
            return false;
        }
        pos += len;
    }
    return true;
}

// Replaces every byte that is not part of valid UTF-8 with the text `\xNN`,
// the same escape that the query language uses for it.
static std::string escape_invalid_utf8(const std::string &s) {
    static constexpr char hex[] = "0123456789abcdef";
    std::string out;
    out.reserve(s.size());
    for (size_t pos = 0; pos < s.size();) {
        size_t len = utf8_sequence_length(s, pos);
        if (len == 0) {
            auto bad = static_cast<uint8_t>(s[pos]);
            out += "\\x";
            out += hex[bad >> 4U];
            out += hex[bad & 0xFU];
            pos += 1;
        } else {
            out.append(s, pos, len);
            pos += len;
        }
    }
    return out;
}

static std::string base64_encode(const std::string &in) {
    static constexpr char b64[] =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    std::string out;
    out.reserve(((in.size() + 2) / 3) * 4);
    for (size_t i = 0; i < in.size(); i += 3) {
        uint32_t v = static_cast<uint8_t>(in[i]) << 16U;
        if (i + 1 < in.size()) {
            v |= static_cast<uint8_t>(in[i + 1]) << 8U;
        }
        if (i + 2 < in.size()) {
            v |= static_cast<uint8_t>(in[i + 2]);
        }
        out += b64[(v >> 18U) & 0x3FU];
        out += b64[(v >> 12U) & 0x3FU];
        out += (i + 1 < in.size()) ? b64[(v >> 6U) & 0x3FU] : '=';
        out += (i + 2 < in.size()) ? b64[v & 0x3FU] : '=';
    }
    return out;
}

// Keeps `files` valid UTF-8 (lossy \xNN for bad bytes) so legacy clients and
// ursacli stay happy, and attaches exact bytes in `raw_names` only for the
// indices that are not valid UTF-8.
static void set_result_files(json &result,
                             const std::vector<std::string> &files) {
    std::vector<std::string> safe_files;
    safe_files.reserve(files.size());
    json raw_names = json::object();
    for (size_t i = 0; i < files.size(); i++) {
        if (is_valid_utf8(files[i])) {
            safe_files.push_back(files[i]);
        } else {
            safe_files.push_back(escape_invalid_utf8(files[i]));
            raw_names[std::to_string(i)] = base64_encode(files[i]);
        }
    }
    result["files"] = std::move(safe_files);
    if (!raw_names.empty()) {
        result["raw_names"] = std::move(raw_names);
    }
}

void Response::write_counters(
    const std::unordered_map<std::string, QueryCounter> &counters) {
    for (const auto &[name, counter] : counters) {
        content["counters"][name]["count"] = counter.count();
        content["counters"][name]["milliseconds"] = counter.duration_ms();
    }
}

Response Response::select(
    const std::vector<std::string> &files,
    const std::unordered_map<std::string, QueryCounter> &counters) {
    Response r("select");
    r.content["result"]["mode"] = "raw";
    set_result_files(r.content["result"], files);

    r.write_counters(counters);

    return r;
}

Response Response::select_from_iterator(const std::vector<std::string> &files,
                                        uint64_t iterator_position,
                                        uint64_t total_files) {
    Response r("select");
    r.content["result"]["mode"] = "raw";
    set_result_files(r.content["result"], files);
    r.content["result"]["iterator_position"] = iterator_position;
    r.content["result"]["total_files"] = total_files;
    return r;
}

Response Response::select_iterator(
    const std::string &iterator, uint64_t file_count,
    const std::unordered_map<std::string, QueryCounter> &counters) {
    Response r("select");
    r.content["result"]["mode"] = "iterator";
    r.content["result"]["file_count"] = file_count;
    r.content["result"]["iterator"] = iterator;

    r.write_counters(counters);

    return r;
}

void Response::mark_quarantined(const std::vector<std::string> &quarantined) {
    if (!quarantined.empty()) {
        content["result"]["quarantined_datasets"] = quarantined;
    }
}

Response Response::ok() {
    Response r("ok");
    r.content["result"]["status"] = "ok";
    return r;
}

Response Response::ping(const std::string &connection_id) {
    Response r("ping");
    r.content["result"]["status"] = "ok";
    r.content["result"]["connection_id"] = connection_id;
    r.content["result"]["ursadb_version"] = std::string(ursadb_version_string);
    return r;
}

Response Response::error(const std::string &message, bool retry) {
    Response r("error");
    r.content["error"]["retry"] = retry;
    r.content["error"]["message"] = message;
    return r;
}

Response Response::topology(const std::vector<DatasetEntry> &datasets,
                            const std::vector<std::string> &quarantined) {
    Response r("topology");
    json datasets_json = std::map<std::string, std::string>{};
    for (auto &dataset : datasets) {
        std::vector<std::string> indexes;
        for (auto &index : dataset.indexes) {
            std::string type_name = get_index_type_name(index.type);
            json index_entry;
            index_entry["type"] = type_name;
            index_entry["size"] = index.size;
            datasets_json[dataset.id]["indexes"].push_back(index_entry);
        }
        datasets_json[dataset.id]["size"] = dataset.size;
        datasets_json[dataset.id]["file_count"] = dataset.file_count;
        datasets_json[dataset.id]["taints"] = dataset.taints;
    }
    r.content["result"]["datasets"] = datasets_json;
    r.content["result"]["quarantined_datasets"] = quarantined;
    return r;
}

Response Response::status(const std::unordered_map<uint64_t, TaskSpec> &tasks,
                          const std::vector<std::string> &quarantined) {
    Response r("status");
    std::vector<json> tasks_json;
    for (auto &[k, task] : tasks) {
        json task_json;
        task_json["id"] = task.id();
        task_json["connection_id"] = task.hex_conn_id();
        task_json["request"] = task.request_str();
        task_json["work_done"] = task.work_done();
        task_json["work_estimated"] = task.work_estimated();
        task_json["epoch_ms"] = task.epoch_ms();
        tasks_json.push_back(task_json);
    }
    r.content["result"]["tasks"] = tasks_json;
    r.content["result"]["ursadb_version"] = std::string(ursadb_version_string);
    r.content["result"]["quarantined_datasets"] = quarantined;
    // Features clients can rely on: empty files are indexed (size 0), the
    // filesize column and leaf exist, select/iterator/pop replies carry
    // quarantined_datasets, and non-UTF-8 names carry base64 in raw_names.
    r.content["result"]["capabilities"] = {"empty_files", "filesize",
                                           "quarantine_flag", "raw_names"};

    return r;
}

Response Response::config(std::unordered_map<std::string, uint64_t> values) {
    Response r("config");
    r.content["result"]["keys"] = values;
    return r;
}

static json escape_invalid_utf8(const json &value) {
    if (value.is_string()) {
        return escape_invalid_utf8(value.get<std::string>());
    }
    if (value.is_array()) {
        json out = json::array();
        for (const auto &item : value) {
            out.push_back(escape_invalid_utf8(item));
        }
        return out;
    }
    if (value.is_object()) {
        json out = json::object();
        for (auto it = value.begin(); it != value.end(); ++it) {
            out[escape_invalid_utf8(it.key())] =
                escape_invalid_utf8(it.value());
        }
        return out;
    }
    return value;
}

std::string Response::to_string() const {
    try {
        return content.dump();
    } catch (const json::type_error &) {
        // A string, usually a file name, is not valid UTF-8 and can't be put
        // in JSON as it is. Escape the bad bytes rather than fail the whole
        // response, so that no result is dropped.
        return escape_invalid_utf8(content).dump();
    }
}
