#include "DatabaseName.h"

#include <cstring>
#include <fstream>
#include <utility>

#include "Json.h"
#include "Utils.h"
#include "spdlog/spdlog.h"

DatabaseName DatabaseName::derive(const std::string &new_type,
                                  const std::string &new_filename) const {
    return DatabaseName(db_base, new_type, id, new_filename);
}

// TODO(unknown): convert all legacy names to DatbaseName.
DatabaseName DatabaseName::parse(fs::path db_base, const std::string &name) {
    auto first_dot = name.find('.');
    auto second_dot = name.find('.', first_dot + 1);
    if (second_dot == std::string::npos) {
        throw std::runtime_error("Invalid dataset ID found");
    }
    std::string type = name.substr(0, first_dot);
    std::string id = name.substr(first_dot + 1, second_dot - first_dot - 1);
    return DatabaseName(std::move(db_base), type, id, name);
}

static bool ends_with(const std::string &str, const std::string &suffix) {
    return str.size() >= suffix.size() &&
           str.compare(str.size() - suffix.size(), suffix.size(), suffix) == 0;
}

static bool starts_with(const std::string &str, const std::string &prefix) {
    return str.compare(0, prefix.size(), prefix) == 0;
}

// An id from random_hex_string(8).
static bool is_id(const std::string &str) {
    return str.size() == 8 &&
           str.find_first_not_of("0123456789abcdef") == std::string::npos;
}

// Whether `stem` (a file name minus ".<db name>") has one of the shapes
// ursadb gives database files: "<set|iterator|itermeta>.<id>" or
// "<files|namecache.files|sizes|gram3|text4|hash4|wide8>.set.<id>".
static bool is_db_file_stem(const std::string &stem) {
    for (const char *type : {"set.", "iterator.", "itermeta."}) {
        if (starts_with(stem, type) && is_id(stem.substr(strlen(type)))) {
            return true;
        }
    }
    for (const char *kind :
         {"files.set.", "namecache.files.set.", "sizes.set.", "gram3.set.",
          "text4.set.", "hash4.set.", "wide8.set."}) {
        if (starts_with(stem, kind) && is_id(stem.substr(strlen(kind)))) {
            return true;
        }
    }
    return false;
}

// Whether `fname` is the database file `db_name` or one of its files.
static bool is_db_file(const std::string &fname, const std::string &db_name) {
    if (fname == db_name) {
        return true;
    }
    const std::string suffix = "." + db_name;
    return ends_with(fname, suffix) &&
           is_db_file_stem(fname.substr(0, fname.size() - suffix.size()));
}

// Whether `fname` is a file of `db_name`, a temporary copy of one included:
// "tmp.<id>.<name>", or "tmp-<id>-<name>" from older versions.
static bool belongs_to(const std::string &fname, const std::string &db_name) {
    if (is_db_file(fname, db_name)) {
        return true;
    }
    constexpr size_t TMP_LEN = 4;  // "tmp." or "tmp-"
    constexpr size_t ID_LEN = 8;
    return fname.size() > TMP_LEN + ID_LEN + 1 &&
           (starts_with(fname, "tmp.") || starts_with(fname, "tmp-")) &&
           fname[TMP_LEN + ID_LEN] == fname[TMP_LEN - 1] &&
           is_id(fname.substr(TMP_LEN, ID_LEN)) &&
           is_db_file(fname.substr(TMP_LEN + ID_LEN + 1), db_name);
}

DbFileKind classify_db_file(const std::string &fname,
                            const std::string &db_name,
                            const std::set<std::string> &other_dbs) {
    if (fname == db_name) {
        return DbFileKind::Database;
    }
    if (fname == db_name + ".lock") {
        return DbFileKind::Lock;
    }
    if (!belongs_to(fname, db_name)) {
        return DbFileKind::Foreign;
    }
    // Names can overlap if databases are named after each other's files.
    // When in doubt, the file isn't ours.
    for (const auto &other : other_dbs) {
        if (other != db_name && belongs_to(fname, other)) {
            return DbFileKind::Foreign;
        }
    }
    return DbFileKind::Owned;
}

std::set<std::string> find_other_databases(const fs::path &dir,
                                           const std::string &db_name) {
    // Since one process per database is enforced, every database that was
    // opened has a "<name>.lock" file next to it.
    std::set<std::string> result;
    for (const auto &entry : fs::directory_iterator(dir)) {
        const std::string fname = entry.path().filename().string();
        if (!ends_with(fname, ".lock")) {
            continue;
        }
        const std::string name = fname.substr(0, fname.size() - 5);
        if (name != db_name && fs::is_regular_file(dir / name)) {
            result.insert(name);
        }
    }
    return result;
}

// A database file is small. Anything bigger is not parsed, and kept.
constexpr uintmax_t MAX_DB_FILE_SIZE = 16 * 1024 * 1024;

// Whether `path` holds what Database::save writes. Errs on the side of true.
static bool maybe_database_file(const fs::path &path) {
    std::error_code ec;
    const uintmax_t size = fs::file_size(path, ec);
    if (ec) {
        return true;
    }
    std::ifstream in(path, std::ifstream::binary);
    if (!in) {
        return true;
    }
    // Indexes are binary, a database is JSON. Skip the former cheaply.
    int first = in.peek();
    while (first == ' ' || first == '\n' || first == '\r' || first == '\t') {
        in.get();
        first = in.peek();
    }
    if (first == std::char_traits<char>::eof()) {
        return in.bad();
    }
    if (first != '{') {
        return false;
    }
    // Too big to parse cheaply. Keep it, it might be a huge db.ursa.
    if (size > MAX_DB_FILE_SIZE) {
        return true;
    }
    try {
        json parsed;
        in >> parsed;
        if (!parsed.is_object()) {
            return false;
        }
        for (const char *key : {"datasets", "config", "version"}) {
            if (parsed.find(key) == parsed.end()) {
                return false;
            }
        }
        return true;
    } catch (const std::exception &) {
        return true;
    }
}

bool is_safe_to_claim(const fs::path &dir, const std::string &fname) {
    if (ends_with(fname, ".lock")) {
        return false;
    }
    std::error_code ec;
    if (fs::exists(dir / (fname + ".lock"), ec) || ec) {
        return false;
    }
    return !maybe_database_file(dir / fname);
}
