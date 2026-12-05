// Tests for the file size column and the `filesize` query leaf.

#include <unistd.h>

#include <algorithm>
#include <fstream>
#include <iterator>
#include <map>
#include <memory>
#include <optional>
#include <random>
#include <set>
#include <string>
#include <unordered_set>
#include <utility>
#include <vector>

#include "catch/Catch.h"
#include "libursa/Command.h"
#include "libursa/DatasetBuilder.h"
#include "libursa/FileSizes.h"
#include "libursa/Json.h"
#include "libursa/MemMap.h"
#include "libursa/OnDiskDataset.h"
#include "libursa/Query.h"
#include "libursa/QueryOptimizer.h"
#include "libursa/QueryParser.h"
#include "libursa/ResultWriter.h"
#include "libursa/Utils.h"

namespace {

class TempDir {
   public:
    fs::path path;

    TempDir() {
        auto pattern =
            (fs::temp_directory_path() / "ursadb-size-XXXXXX").string();
        REQUIRE(::mkdtemp(pattern.data()) != nullptr);
        path = pattern;
    }

    ~TempDir() {
        std::error_code error;
        fs::remove_all(path, error);
    }
};

using Names = std::set<std::string>;

std::string write_sample(const fs::path &dir, const std::string &name,
                         const std::string &content) {
    fs::path path = dir / name;
    std::ofstream out(path, std::ofstream::binary);
    out << content;
    out.close();
    REQUIRE(out.good());
    return path.string();
}

std::string dataset_name(const std::string &id) {
    return "set." + id + ".db.ursa";
}

// Indexes the given files into a new dataset and returns its name.
std::string build(const fs::path &dir, const std::string &id,
                  const std::vector<std::string> &paths,
                  BuilderType builder_type = BuilderType::FLAT) {
    DatasetBuilder builder(builder_type, {IndexType::GRAM3});
    for (const auto &path : paths) {
        builder.index(path);
    }
    builder.save(dir, dataset_name(id));
    return dataset_name(id);
}

// Makes a dataset look like one written before sizes existed.
void forget_sizes(const fs::path &dir, const std::string &name) {
    json meta;
    std::ifstream(dir / name) >> meta;
    REQUIRE(meta.count("filesizes") == 1);
    fs::remove(dir / meta["filesizes"].get<std::string>());
    meta.erase("filesizes");
    std::ofstream(dir / name) << meta;
}

std::string merge(const fs::path &dir, const std::string &id,
                  const std::vector<std::string> &names) {
    std::vector<std::unique_ptr<OnDiskDataset>> loaded;
    std::vector<const OnDiskDataset *> inputs;
    for (const auto &name : names) {
        loaded.push_back(std::make_unique<OnDiskDataset>(dir, name));
        inputs.push_back(loaded.back().get());
    }
    OnDiskDataset::merge(dir, dataset_name(id), inputs, nullptr);
    return dataset_name(id);
}

Names select(const OnDiskDataset &ds, const std::string &query) {
    auto command = parse_command("select " + query + ";");
    InMemoryResultWriter out;
    QueryCounters counters;
    auto types = ds.index_types();
    Query plan = q_optimize(std::get<SelectCommand>(command).get_query().plan(
        std::unordered_set<IndexType>(types.begin(), types.end())));
    ds.execute_plan(plan, &out, &counters);
    Names names(out.get().begin(), out.get().end());
    // No file is ever reported twice.
    REQUIRE(names.size() == out.get().size());
    return names;
}

// Stored size of every file of the dataset, by name.
std::map<std::string, uint64_t> stored_sizes(const OnDiskDataset &ds) {
    std::map<std::string, uint64_t> out;
    FileId fid = 0;
    ds.for_each_filename([&](const std::string &name) {
        out[name] = ds.get_file_size(fid);
        fid += 1;
    });
    return out;
}

Query parse_query(const std::string &query) {
    auto command = parse_command("select " + query + ";");
    return std::get<SelectCommand>(command).get_query().plan({});
}

}  // namespace

TEST_CASE("filesize leaf syntax", "[filesize][queryparser]") {
    auto get = [](const std::string &text) {
        auto command = parse_command("select " + text + ";");
        return std::get<SelectCommand>(std::move(command));
    };
    CHECK(get("filesize < 10").get_query() == q_filesize(SizeOp::LT, 10));
    CHECK(get("filesize <= 10").get_query() == q_filesize(SizeOp::LE, 10));
    CHECK(get("filesize > 10").get_query() == q_filesize(SizeOp::GT, 10));
    CHECK(get("filesize >= 10").get_query() == q_filesize(SizeOp::GE, 10));
    CHECK(get("filesize<=0").get_query() == q_filesize(SizeOp::LE, 0));
    CHECK(get("filesize   <   18446744073709551615").get_query() ==
          q_filesize(SizeOp::LT, UINT64_MAX));
    CHECK_FALSE(get("filesize < 10").get_query() == q_filesize(SizeOp::LE, 10));
    CHECK_FALSE(get("filesize < 10").get_query() == q_filesize(SizeOp::LT, 11));

    {
        std::vector<Query> expected;
        QString literal;
        literal.emplace_back(QToken::single('a'));
        expected.emplace_back(q(std::move(literal)));
        expected.emplace_back(q_filesize(SizeOp::LT, 5));
        Query both = q_and(std::move(expected));
        CHECK(get("\"a\" & filesize < 5").get_query() == both);
    }
    // Usable wherever a string is.
    get("(\"abc\" | \"def\") & filesize <= 4096");
    get("filesize >= 16 & \"abc\" & filesize < 4096");
    get("min 2 of (\"abc\", filesize < 5, \"def\")");
    get("\"abc\" | filesize < 5");

    for (const char *bad :
         {"filesize", "filesize <", "filesize 5", "filesize == 5",
          "filesize = 5", "filesize != 5", "filesize < -1", "filesize < 1KB",
          "filesize < 0x10", "filesize < 18446744073709551616", "5 > filesize",
          "filesize < \"abc\""}) {
        INFO(bad);
        CHECK_THROWS(parse_command(std::string("select ") + bad + ";"));
    }
}

TEST_CASE("a size bound survives planning and optimisation", "[filesize]") {
    CHECK(parse_query("filesize < 7") == q_filesize(SizeOp::LT, 7));
    std::ostringstream text;
    text << parse_query("filesize >= 7");
    CHECK(text.str() == "filesize>=7");
}

TEST_CASE("size file round trip and validation", "[filesize]") {
    TempDir tmp;
    const std::vector<uint64_t> sizes = {0, 1, FileSizes::UNKNOWN, 1ULL << 40U,
                                         UINT64_MAX - 1};
    FileSizes::write(tmp.path / "sizes.x", sizes);
    CHECK(fs::file_size(tmp.path / "sizes.x") == 24 + 8 * sizes.size());
    {
        FileSizes loaded(tmp.path / "sizes.x", sizes.size());
        for (size_t i = 0; i < sizes.size(); i++) {
            CHECK(loaded.get(i) == sizes[i]);
        }
        CHECK(loaded.get(sizes.size()) == FileSizes::UNKNOWN);
        CHECK(loaded.get(UINT32_MAX) == FileSizes::UNKNOWN);
    }
    // A new size file never replaces an existing one.
    CHECK_THROWS(FileSizes::write(tmp.path / "sizes.x", sizes));
    // For a different number of files.
    CHECK_THROWS(FileSizes(tmp.path / "sizes.x", sizes.size() + 1));
    CHECK_THROWS(FileSizes(tmp.path / "sizes.x", sizes.size() - 1));
    CHECK_THROWS(FileSizes(tmp.path / "sizes.missing", 1));

    auto corrupt = [&](uint64_t offset) {
        fs::copy_file(tmp.path / "sizes.x", tmp.path / "sizes.y");
        std::fstream file(tmp.path / "sizes.y", std::fstream::in |
                                                    std::fstream::out |
                                                    std::fstream::binary);
        file.seekp(offset);
        file.put('\x7f');
        file.close();
        CHECK_THROWS(FileSizes(tmp.path / "sizes.y", sizes.size()));
        fs::remove(tmp.path / "sizes.y");
    };
    corrupt(0);           // magic
    corrupt(4);           // version
    corrupt(8);           // count
    corrupt(16);          // checksum
    corrupt(24);          // a value
    corrupt(24 + 8 * 4);  // the last value

    fs::resize_file(tmp.path / "sizes.x", 24 + 8 * sizes.size() - 1);
    CHECK_THROWS(FileSizes(tmp.path / "sizes.x", sizes.size()));
    fs::resize_file(tmp.path / "sizes.x", 3);
    CHECK_THROWS(FileSizes(tmp.path / "sizes.x", 0));

    FileSizes::write(tmp.path / "sizes.empty", {});
    FileSizes empty(tmp.path / "sizes.empty", 0);
    CHECK(empty.get(0) == FileSizes::UNKNOWN);

    // An incomplete size file can't be finished.
    FileSizes::Writer writer(tmp.path / "sizes.short", 2);
    writer.append(1);
    CHECK_THROWS(writer.finish());
}

TEST_CASE("stored size is the length of the indexed bytes", "[filesize]") {
    TempDir tmp;
    auto builder_type = GENERATE(BuilderType::FLAT, BuilderType::BITMAP);

    std::map<std::string, uint64_t> expected;
    std::vector<std::string> paths;
    for (uint64_t length : {1, 2, 3, 4, 255, 4096, 4097, 300000}) {
        std::string content(length, 'x');
        for (size_t i = 0; i < content.size(); i++) {
            content[i] = static_cast<char>('a' + (i * 7 + length) % 23);
        }
        paths.push_back(
            write_sample(tmp.path, "f" + std::to_string(length), content));
        expected[paths.back()] = length;
    }

    // A file that only looks empty but has contents (like
    // /proc/self/cmdline) can't be indexed, so it takes no file id and
    // can't shift the sizes of the files after it.
    DatasetBuilder builder(builder_type, {IndexType::GRAM3});
    builder.index(paths[0]);
    CHECK_THROWS_AS(builder.index("/proc/self/cmdline"), nonempty_file_error);
    for (size_t i = 1; i < paths.size(); i++) {
        builder.index(paths[i]);
    }
    builder.save(tmp.path, dataset_name("a"));

    OnDiskDataset ds(tmp.path, dataset_name("a"));
    REQUIRE(ds.has_file_sizes());
    REQUIRE(ds.get_sizes_fname() == "sizes." + dataset_name("a"));
    CHECK(stored_sizes(ds) == expected);
    for (const auto &[path, size] : expected) {
        CHECK(fs::file_size(path) == size);
    }
    CHECK(ds.get_file_size(paths.size()) == FileSizes::UNKNOWN);
}

TEST_CASE("empty file is indexed with size 0", "[filesize]") {
    // An empty file has no ngrams, but a rule like `filesize == 0` matches
    // it, so it must get a file id like any other file.
    TempDir tmp;
    auto builder_type = GENERATE(BuilderType::FLAT, BuilderType::BITMAP);
    std::string before = write_sample(tmp.path, "before", "abcdef");
    std::string empty = write_sample(tmp.path, "empty", "");
    std::string after = write_sample(tmp.path, "after", "ghijkl");

    DatasetBuilder builder(builder_type, {IndexType::GRAM3});
    builder.index(before);
    builder.index(empty);
    builder.index(after);
    builder.save(tmp.path, dataset_name("a"));

    OnDiskDataset ds(tmp.path, dataset_name("a"));
    CHECK(ds.get_file_count() == 3);
    CHECK(stored_sizes(ds) ==
          std::map<std::string, uint64_t>{{before, 6}, {empty, 0}, {after, 6}});
}

TEST_CASE("size bounds are exact at the boundary", "[filesize]") {
    TempDir tmp;
    std::string small = write_sample(tmp.path, "small", "abcdefghi");
    std::string exact = write_sample(tmp.path, "exact", "abcdefghij");
    std::string large = write_sample(tmp.path, "large", "abcdefghijk");
    std::string other = write_sample(tmp.path, "other", "zzzzzzzzzz");
    OnDiskDataset ds(tmp.path,
                     build(tmp.path, "a", {small, exact, large, other}));

    // The strings select small, exact and large. `exact` is 10 bytes long.
    CHECK(select(ds, "\"abcdef\"") == Names{small, exact, large});
    CHECK(select(ds, "\"abcdef\" & filesize < 10") == Names{small});
    CHECK(select(ds, "\"abcdef\" & filesize <= 10") == Names{small, exact});
    CHECK(select(ds, "\"abcdef\" & filesize < 11") == Names{small, exact});
    CHECK(select(ds, "\"abcdef\" & filesize <= 9") == Names{small});
    CHECK(select(ds, "\"abcdef\" & filesize > 10") == Names{large});
    CHECK(select(ds, "\"abcdef\" & filesize >= 10") == Names{exact, large});
    CHECK(select(ds, "\"abcdef\" & filesize > 9") == Names{exact, large});
    CHECK(select(ds, "filesize <= 10 & \"abcdef\"") == Names{small, exact});
    CHECK(select(ds, "\"abcdef\" & filesize >= 10 & filesize <= 10") ==
          Names{exact});
    CHECK(select(ds, "\"abcdef\" & filesize > 10 & filesize < 10").empty());
    CHECK(select(ds, "\"abcdef\" & filesize < 0").empty());
    CHECK(select(ds, "\"abcdef\" & filesize <= 18446744073709551615") ==
          Names{small, exact, large});
    CHECK(select(ds, "\"abcdef\" & filesize > 18446744073709551615").empty());

    // On its own, and when no string narrows the result first.
    CHECK(select(ds, "filesize <= 10") == Names{small, exact, other});
    CHECK(select(ds, "filesize >= 0") == Names{small, exact, large, other});
    CHECK(select(ds, "filesize > 11").empty());
    CHECK(select(ds, "\"ab\" & filesize > 10") == Names{large});

    // Under OR and MIN OF.
    CHECK(select(ds, "\"zzzz\" | filesize < 10") == Names{small, other});
    CHECK(select(ds, "\"zzzz\" | (\"abcdef\" & filesize > 10)") ==
          Names{large, other});
    CHECK(select(ds, "min 2 of (\"abcdef\", \"zzzz\", filesize <= 10)") ==
          Names{small, exact, other});
    CHECK(select(ds, "min 3 of (\"abcdef\", filesize >= 10, filesize <= 10)") ==
          Names{exact});
}

TEST_CASE("an unknown size never excludes a file", "[filesize]") {
    TempDir tmp;
    std::string a = write_sample(tmp.path, "a", "abcdefghi");
    std::string b = write_sample(tmp.path, "b", "abcdefghijklmnop");
    const std::vector<std::string> impossible = {
        "\"abcdef\" & filesize < 0",
        "\"abcdef\" & filesize < 1",
        "\"abcdef\" & filesize > 18446744073709551614",
        "\"abcdef\" & filesize > 5 & filesize < 5",
        "filesize < 0",
        "min 2 of (\"abcdef\", filesize < 1, filesize < 2)"};
    std::string name = build(tmp.path, "a", {a, b});
    {
        OnDiskDataset sized(tmp.path, name);
        for (const auto &query : impossible) {
            INFO(query);
            CHECK(select(sized, query).empty());
        }
    }

    SECTION("dataset written before sizes existed") {
        forget_sizes(tmp.path, name);
    }
    SECTION("size file is missing") {
        fs::remove(tmp.path / ("sizes." + name));
    }
    SECTION("size file is truncated") {
        fs::resize_file(tmp.path / ("sizes." + name), 20);
    }
    SECTION("size file is for another dataset") {
        fs::remove(tmp.path / ("sizes." + name));
        FileSizes::write(tmp.path / ("sizes." + name), {1, 2, 3});
    }
    SECTION("size file is garbage") {
        std::ofstream(tmp.path / ("sizes." + name), std::ofstream::trunc)
            << std::string(32, 'A');
    }

    OnDiskDataset ds(tmp.path, name);
    CHECK_FALSE(ds.has_file_sizes());
    CHECK(ds.get_file_size(0) == FileSizes::UNKNOWN);
    for (const auto &query : impossible) {
        INFO(query);
        CHECK(select(ds, query) == Names{a, b});
    }
}

TEST_CASE("single files of unknown size stay candidates", "[filesize]") {
    TempDir tmp;
    std::string a = write_sample(tmp.path, "a", "abcdefghi");
    std::string b = write_sample(tmp.path, "b", "abcdefghi");
    std::string name = build(tmp.path, "a", {a, b});
    // Mark b as unknown, the way a merge with an old dataset does.
    fs::remove(tmp.path / ("sizes." + name));
    FileSizes::write(tmp.path / ("sizes." + name), {9, FileSizes::UNKNOWN});

    OnDiskDataset ds(tmp.path, name);
    REQUIRE(ds.has_file_sizes());
    CHECK(select(ds, "\"abcdef\" & filesize < 9") == Names{b});
    CHECK(select(ds, "\"abcdef\" & filesize <= 9") == Names{a, b});
    CHECK(select(ds, "\"abcdef\" & filesize > 9") == Names{b});
    CHECK(select(ds, "filesize < 0") == Names{b});
    CHECK(select(ds, "filesize > 18446744073709551614") == Names{b});
}

TEST_CASE("merge keeps sizes aligned with file ids", "[filesize][merge]") {
    TempDir tmp;
    std::map<std::string, uint64_t> truth;
    auto make = [&](const std::string &id, int files, int base) {
        std::vector<std::string> paths;
        for (int i = 0; i < files; i++) {
            std::string content = "common-" + id + "-";
            content.append(base + i * 3, static_cast<char>('a' + i % 26));
            paths.push_back(
                write_sample(tmp.path, id + std::to_string(i), content));
            truth[paths.back()] = content.size();
        }
        return build(tmp.path, id, paths);
    };
    std::string a = make("a", 5, 10);
    std::string b = make("b", 3, 100);
    std::string c = make("c", 7, 1000);

    SECTION("all inputs have sizes") {
        OnDiskDataset merged(tmp.path, merge(tmp.path, "m", {a, b, c}));
        REQUIRE(merged.has_file_sizes());
        CHECK(merged.get_file_count() == 15);
        CHECK(stored_sizes(merged) == truth);
        for (const auto &[path, size] : truth) {
            const std::string bound = std::to_string(size);
            Names below = select(merged, "\"common-\" & filesize < " + bound);
            Names upto = select(merged, "\"common-\" & filesize <= " + bound);
            CHECK(below.count(path) == 0);
            CHECK(upto.count(path) == 1);
            for (const auto &[other, other_size] : truth) {
                CHECK(below.count(other) == (other_size < size ? 1 : 0));
                CHECK(upto.count(other) == (other_size <= size ? 1 : 0));
            }
        }
    }
    SECTION("an input without sizes becomes unknown") {
        forget_sizes(tmp.path, b);
        OnDiskDataset merged(tmp.path, merge(tmp.path, "m", {a, b, c}));
        REQUIRE(merged.has_file_sizes());
        Names unsized;
        for (const auto &[path, size] : stored_sizes(merged)) {
            if (path.find("/b") != std::string::npos) {
                CHECK(size == FileSizes::UNKNOWN);
                unsized.insert(path);
            } else {
                CHECK(size == truth.at(path));
            }
        }
        REQUIRE(unsized.size() == 3);
        // Files of b can't be ruled out by size, everything else can.
        CHECK(select(merged, "\"common-\" & filesize < 1") == unsized);
        Names with_b = select(merged, "\"common-\" & filesize <= 26");
        Names expected = unsized;
        for (const auto &[path, size] : truth) {
            if (size <= 26) {
                expected.insert(path);
            }
        }
        CHECK(with_b == expected);

        // Merging again keeps the unknowns unknown.
        std::string d = make("d", 2, 50);
        OnDiskDataset again(tmp.path,
                            merge(tmp.path, "n", {d, "set.m.db.ursa"}));
        auto sizes = stored_sizes(again);
        CHECK(sizes.size() == 17);
        for (const auto &[path, size] : sizes) {
            bool from_b = unsized.count(path) > 0;
            CHECK(size == (from_b ? FileSizes::UNKNOWN : truth.at(path)));
        }
    }
    SECTION("the first input has no sizes") {
        forget_sizes(tmp.path, a);
        OnDiskDataset merged(tmp.path, merge(tmp.path, "m", {a, b}));
        REQUIRE(merged.has_file_sizes());
        for (const auto &[path, size] : stored_sizes(merged)) {
            bool from_a = path.find("/a") != std::string::npos;
            CHECK(size == (from_a ? FileSizes::UNKNOWN : truth.at(path)));
        }
    }
    SECTION("no input has sizes") {
        forget_sizes(tmp.path, a);
        forget_sizes(tmp.path, b);
        OnDiskDataset merged(tmp.path, merge(tmp.path, "m", {a, b}));
        CHECK_FALSE(merged.has_file_sizes());
        CHECK_FALSE(merged.get_sizes_fname().has_value());
        CHECK_FALSE(fs::exists(tmp.path / "sizes.set.m.db.ursa"));
        CHECK(select(merged, "\"common-\" & filesize < 1").size() == 8);
    }
}

TEST_CASE("the size file follows the dataset", "[filesize]") {
    TempDir tmp;
    std::string a = write_sample(tmp.path, "a", "abcdefghi");
    std::string name = build(tmp.path, "a", {a});
    const fs::path sizes_path = tmp.path / ("sizes." + name);
    REQUIRE(fs::is_regular_file(sizes_path));

    {
        // Saving the metadata again (a taint change does this) keeps it.
        OnDiskDataset ds(tmp.path, name);
        ds.toggle_taint("x");
        ds.save();
    }
    OnDiskDataset ds(tmp.path, name);
    CHECK(ds.has_file_sizes());
    CHECK(select(ds, "\"abcdef\" & filesize < 9").empty());

    ds.drop();
    CHECK_FALSE(fs::exists(sizes_path));
    CHECK_FALSE(fs::exists(tmp.path / name));
}

TEST_CASE("a failed operation leaves no size file behind", "[filesize]") {
    TempDir tmp;
    std::string a = write_sample(tmp.path, "a", "abcdefghi");
    std::string b = write_sample(tmp.path, "b", "abcdefghijkl");
    std::string first = build(tmp.path, "a", {a});
    std::string second = build(tmp.path, "b", {b});

    SECTION("cleaning up a dataset") {
        OnDiskDataset::remove_files(tmp.path, first);
        CHECK_FALSE(fs::exists(tmp.path / ("sizes." + first)));
        CHECK(fs::exists(tmp.path / ("sizes." + second)));
    }
    SECTION("a merge that can't finish") {
        // The size file can't be created, so the merge fails after the
        // indexes and the file list were written.
        fs::create_directory(tmp.path / ("sizes." + dataset_name("m")));
        CHECK_THROWS(merge(tmp.path, "m", {first, second}));
        CHECK_FALSE(fs::exists(tmp.path / dataset_name("m")));
        CHECK_FALSE(fs::exists(tmp.path / ("files." + dataset_name("m"))));
        // The inputs are untouched.
        OnDiskDataset ds(tmp.path, first);
        CHECK(ds.has_file_sizes());
        CHECK(ds.get_file_size(0) == 9);
    }
}

// ---- differential test against the true file lengths ----

namespace {

struct Corpus {
    // What the dataset knows about every file; unset when unknown.
    std::map<std::string, std::optional<uint64_t>> known;
};

struct Node {
    enum Kind : uint8_t { STRING, SIZE, AND, OR, MIN_OF } kind;
    std::string text;  // STRING
    SizeBound bound{SizeOp::LT, 0};
    uint32_t count = 0;
    std::vector<Node> children;
};

std::string render(const Node &node) {
    auto join = [&](const char *separator) {
        std::string out;
        for (size_t i = 0; i < node.children.size(); i++) {
            out += (i == 0 ? "" : separator) + render(node.children[i]);
        }
        return out;
    };
    switch (node.kind) {
        case Node::STRING:
            return "\"" + node.text + "\"";
        case Node::SIZE: {
            const char *op = node.bound.op == SizeOp::LT   ? "<"
                             : node.bound.op == SizeOp::LE ? "<="
                             : node.bound.op == SizeOp::GT ? ">"
                                                           : ">=";
            return std::string("filesize ") + op + " " +
                   std::to_string(node.bound.value);
        }
        case Node::AND:
            return "(" + join(" & ") + ")";
        case Node::OR:
            return "(" + join(" | ") + ")";
        case Node::MIN_OF:
            return "min " + std::to_string(node.count) + " of (" + join(", ") +
                   ")";
    }
    return "";
}

// What the query must return: strings are answered by the index itself (a
// query without any size bound), size bounds by the true file lengths.
Names expect(const Node &node, const OnDiskDataset &ds, const Corpus &corpus) {
    Names out;
    if (node.kind == Node::STRING) {
        return select(ds, render(node));
    }
    if (node.kind == Node::SIZE) {
        for (const auto &[name, size] : corpus.known) {
            if (!size || node.bound.accepts(*size)) {
                out.insert(name);
            }
        }
        return out;
    }
    std::map<std::string, uint32_t> votes;
    for (const auto &child : node.children) {
        for (const auto &name : expect(child, ds, corpus)) {
            votes[name] += 1;
        }
    }
    uint32_t needed = node.kind == Node::AND  ? node.children.size()
                      : node.kind == Node::OR ? 1
                                              : node.count;
    for (const auto &[name, _] : corpus.known) {
        if (votes[name] >= needed) {
            out.insert(name);
        }
    }
    return out;
}

Node random_node(std::mt19937 *rng, const std::vector<uint64_t> &lengths,
                 int depth) {
    auto pick = [&](int n) {
        return std::uniform_int_distribution<int>(0, n - 1)(*rng);
    };
    Node node;
    int kind = pick(depth >= 3 ? 2 : 6);
    if (kind == 0) {
        node.kind = Node::STRING;
        int length = 3 + pick(3);
        for (int i = 0; i < length; i++) {
            node.text.push_back(static_cast<char>('a' + pick(3)));
        }
    } else if (kind == 1) {
        node.kind = Node::SIZE;
        node.bound.op = static_cast<SizeOp>(pick(4));
        // Mostly right at a real file length, where an off-by-one shows.
        uint64_t base = lengths[pick(lengths.size())];
        int choice = pick(8);
        node.bound.value = choice == 0   ? 0
                           : choice == 1 ? UINT64_MAX
                           : choice == 2 ? base + 1
                           : choice == 3 ? base - 1
                                         : base;
    } else {
        node.kind = kind <= 3 ? Node::AND : kind == 4 ? Node::OR : Node::MIN_OF;
        int children = 1 + pick(4);
        for (int i = 0; i < children; i++) {
            node.children.push_back(random_node(rng, lengths, depth + 1));
        }
        node.count = pick(children + 2);
    }
    return node;
}

}  // namespace

TEST_CASE("size leaf agrees with the true file lengths", "[filesize][diff]") {
    TempDir tmp;
    std::mt19937 rng(20261205);
    auto pick = [&](int n) {
        return std::uniform_int_distribution<int>(0, n - 1)(rng);
    };

    std::map<std::string, uint64_t> truth;
    std::vector<uint64_t> lengths;
    auto make = [&](const std::string &id, int files) {
        std::vector<std::string> paths;
        for (int i = 0; i < files; i++) {
            // Few distinct lengths and a tiny alphabet, so bounds and
            // strings both split the files in many different ways.
            std::string content(1 + pick(40), 'a');
            for (auto &c : content) {
                c = static_cast<char>('a' + pick(3));
            }
            paths.push_back(
                write_sample(tmp.path, id + "_" + std::to_string(i), content));
            truth[paths.back()] = content.size();
            lengths.push_back(content.size());
        }
        // The bitmap builder holds at most 8 files.
        return build(tmp.path, id, paths,
                     files <= 8 ? BuilderType::BITMAP : BuilderType::FLAT);
    };

    std::string sized = make("a", 60);
    std::string old = make("b", 40);
    forget_sizes(tmp.path, old);
    std::string c = make("c", 30);
    std::string d = make("d", 50);
    std::string e = make("e", 20);
    forget_sizes(tmp.path, e);
    std::string f = make("f", 25);
    std::string merged = merge(tmp.path, "m", {c, d});
    std::string g = make("g", 8);
    std::string mixed = merge(tmp.path, "x", {e, f, g, merged});

    int narrowed = 0;
    for (const auto &name : {sized, old, merged, mixed}) {
        OnDiskDataset ds(tmp.path, name);
        Corpus corpus;
        for (const auto &[path, size] : stored_sizes(ds)) {
            if (size == FileSizes::UNKNOWN) {
                corpus.known[path] = std::nullopt;
            } else {
                // The stored size is the true one.
                REQUIRE(size == truth.at(path));
                REQUIRE(size == fs::file_size(path));
                corpus.known[path] = size;
            }
        }

        for (int round = 0; round < 400; round++) {
            Node query = random_node(&rng, lengths, 0);
            std::string text = render(query);
            INFO(name << ": " << text);
            REQUIRE(select(ds, text) == expect(query, ds, corpus));

            // The case the translator emits: a query and a top-level bound.
            // The result is the plain result, filtered by the true length.
            Node bound = random_node(&rng, lengths, 3);
            while (bound.kind != Node::SIZE) {
                bound = random_node(&rng, lengths, 3);
            }
            Names plain = select(ds, text);
            Names filtered;
            for (const auto &path : plain) {
                if (!corpus.known.at(path) ||
                    bound.bound.accepts(truth.at(path))) {
                    filtered.insert(path);
                }
            }
            INFO("bound: " << render(bound));
            REQUIRE(select(ds, text + " & " + render(bound)) == filtered);
            REQUIRE(select(ds, render(bound) + " & " + text) == filtered);
            narrowed += filtered.size() < plain.size() ? 1 : 0;
        }
    }
    // The test is only worth something if bounds do narrow results.
    CHECK(narrowed > 200);
}

namespace {

// Rewrites a size file as version 1 (no checksum field).
void downgrade_to_v1(const fs::path &path) {
    std::string data;
    {
        std::ifstream in(path, std::ifstream::binary);
        data.assign(std::istreambuf_iterator<char>(in), {});
    }
    data.erase(16, 8);
    const uint32_t version = 1;
    data.replace(4, 4, reinterpret_cast<const char *>(&version), 4);
    fs::remove(path);
    std::ofstream(path, std::ofstream::binary) << data;
}

std::string sizes_path(const fs::path &dir, const std::string &name) {
    json meta;
    std::ifstream(dir / name) >> meta;
    return (dir / meta["filesizes"].get<std::string>()).string();
}

}  // namespace

TEST_CASE("rotten size values make every size unknown", "[filesize]") {
    TempDir tmp;
    std::string a = write_sample(tmp.path, "a", "abcdefghi");
    std::string b = write_sample(tmp.path, "b", "abcdefghijklmnop");
    std::string name = build(tmp.path, "a", {a, b});
    {
        OnDiskDataset ds(tmp.path, name);
        CHECK(select(ds, "\"abcdef\" & filesize > 10") == Names{b});
    }
    // Flip one byte of a value, leaving the header alone: "a" now claims to
    // be 4 bytes long.
    {
        std::fstream file(sizes_path(tmp.path, name), std::fstream::in |
                                                          std::fstream::out |
                                                          std::fstream::binary);
        file.seekp(24);
        file.put('\x04');
    }
    OnDiskDataset ds(tmp.path, name);
    CHECK_FALSE(ds.has_file_sizes());
    CHECK(ds.get_file_size(0) == FileSizes::UNKNOWN);
    CHECK(select(ds, "\"abcdef\" & filesize > 10") == Names{a, b});
    CHECK(select(ds, "\"abcdef\" & filesize < 5") == Names{a, b});
}

TEST_CASE("version 1 size files still load", "[filesize]") {
    TempDir tmp;
    std::string a = write_sample(tmp.path, "a", "abcdefghi");
    std::string b = write_sample(tmp.path, "b", "abcdefghijklmnop");
    std::string name = build(tmp.path, "a", {a, b});
    downgrade_to_v1(sizes_path(tmp.path, name));
    OnDiskDataset ds(tmp.path, name);
    REQUIRE(ds.has_file_sizes());
    CHECK(select(ds, "\"abcdef\" & filesize > 10") == Names{b});
    CHECK(select(ds, "\"abcdef\" & filesize < 10") == Names{a});
    // Merging writes a current version file.
    std::string c = write_sample(tmp.path, "c", "abcdefghijklmnopqrstuvw");
    std::string other = build(tmp.path, "c", {c});
    std::string merged = merge(tmp.path, "b", {name, other});
    OnDiskDataset out(tmp.path, merged);
    REQUIRE(out.has_file_sizes());
    CHECK(select(out, "\"abcdef\" & filesize > 10") == Names{b, c});
    std::ifstream in(sizes_path(tmp.path, merged), std::ifstream::binary);
    uint32_t version = 0;
    in.seekg(4);
    in.read(reinterpret_cast<char *>(&version), sizeof(version));
    CHECK(version == FileSizes::VERSION);
}

TEST_CASE("a non-string filesizes key means unknown sizes", "[filesize]") {
    TempDir tmp;
    std::string a = write_sample(tmp.path, "a", "abcdefghi");
    std::string b = write_sample(tmp.path, "b", "abcdefghijklmnop");
    std::string name = build(tmp.path, "a", {a, b});
    json meta;
    std::ifstream(tmp.path / name) >> meta;
    meta["filesizes"] = 7;
    std::ofstream(tmp.path / name) << meta;
    OnDiskDataset ds(tmp.path, name);
    CHECK_FALSE(ds.has_file_sizes());
    CHECK(select(ds, "\"abcdef\" & filesize > 100") == Names{a, b});
}

TEST_CASE("size 0 file that blocks on read does not hang", "[filesize]") {
    // As root, /proc/kmsg reports size 0 and a plain read blocks until there
    // is a kernel message. The probe must not wait for it. Other users (and
    // systems without it) can't open the file, which is skipped too.
    DatasetBuilder builder(BuilderType::FLAT, {IndexType::GRAM3});
    CHECK_THROWS_AS(builder.index("/proc/kmsg"), std::runtime_error);
}
