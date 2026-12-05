#pragma once

#include <cstdint>
#include <experimental/filesystem>
#include <set>
#include <string>

// TODO get rid of this define
namespace fs = std::experimental::filesystem;

// Represents a name in the database. Usually a filename of the form
// "type.id.dbname", for exmaple "set.23381d1f.db.ursa".
// In case of manual rename, filename may not match this format.
class DatabaseName {
    fs::path db_base;
    std::string type;
    std::string id;
    std::string filename;

   public:
    DatabaseName(fs::path db_base, std::string type, std::string id,
                 std::string filename)
        : db_base(db_base), type(type), id(id), filename(filename) {}

    DatabaseName derive(const std::string &new_type,
                        const std::string &new_filename) const;

    const std::string &get_id() const { return id; }

    fs::path get_full_path() const { return db_base / filename; }

    const std::string &get_filename() const { return filename; }

    // TODO: this method should not exist, convert all legacy name occurences
    // to DatbaseName.
    static DatabaseName parse(fs::path db_base, const std::string &name);
};

// What a file found in the database directory is, as seen by ursadb_trim.
enum class DbFileKind : uint8_t {
    // The database file itself.
    Database,
    // The lock file next to the database file.
    Lock,
    // Named after this database: a dataset, index, iterator, or temporary
    // file. If the database doesn't refer to it, it's an orphan.
    Owned,
    // Anything else. It may belong to another database, so leave it alone.
    Foreign,
};

// Classifies `fname` (a file name, not a path) found next to `db_name`.
// A file is Owned only if its name has exactly a shape ursadb gives this
// database's files: "set.<id>.<db>", "gram3.set.<id>.<db>",
// "files.set.<id>.<db>", "iterator.<id>.<db>" and so on, or a temporary
// "tmp.<id>.<one of those or db>" (older versions used "tmp-<id>-...").
// Files of another database in the same folder (`other_dbs`, see
// find_other_databases) are never Owned, even if the names overlap.
DbFileKind classify_db_file(const std::string &fname,
                            const std::string &db_name,
                            const std::set<std::string> &other_dbs = {});

// Names of the other databases in `dir`: every "<name>" that has a
// "<name>.lock" file next to it, except `db_name`.
std::set<std::string> find_other_databases(const fs::path &dir,
                                           const std::string &db_name);

// Last check before trim deletes an Owned file `fname` in `dir`. False if
// it could be a database: its name ends with ".lock", it has a lock file of
// its own, or it looks like (or can't be read as) a database file.
bool is_safe_to_claim(const fs::path &dir, const std::string &fname);
