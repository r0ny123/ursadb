// Tests for the query planner and the query execution path.

#include <unistd.h>

#include <algorithm>
#include <fstream>
#include <map>
#include <memory>
#include <random>
#include <set>
#include <string>
#include <unordered_set>
#include <utility>
#include <vector>

#include "catch/Catch.h"
#include "libursa/DatabaseSnapshot.h"
#include "libursa/DatasetBuilder.h"
#include "libursa/OnDiskDataset.h"
#include "libursa/OnDiskIndex.h"
#include "libursa/Query.h"
#include "libursa/QueryOptimizer.h"
#include "libursa/ResultWriter.h"
#include "libursa/SortedRun.h"
#include "libursa/Utils.h"

TEST_CASE("moving a run keeps its buffer", "[move]") {
    std::vector<uint32_t> ids{1, 5, 9, 1000};
    SortedRun run(std::move(ids));
    const uint32_t *data = run.decompressed().data();
    SortedRun moved(std::move(run));
    REQUIRE(moved.decompressed().data() == data);
    REQUIRE(moved.decompressed() == std::vector<uint32_t>{1, 5, 9, 1000});
}

TEST_CASE("merge helper takes the footer without a copy", "[move]") {
    std::vector<uint64_t> offsets(1024, 16);
    const uint64_t *data = offsets.data();
    IndexMergeHelper helper(nullptr, 1, std::move(offsets));
    REQUIRE(helper.run_offset_cache.data() == data);
}

// ---- differential test: planned execution vs a brute-force oracle ----

namespace {

// Alphabet for random files: letters and digits (text4 and wide8 grams),
// NUL (wide strings), and a few bytes outside the text alphabet.
const std::vector<uint8_t> ALPHABET = {'a', 'b', 'c', 'd',  'A',  'B',
                                       '0', '1', 0,   0x90, 0xff, 0x0a};

struct TestDataset {
    std::string id;
    bool tainted = false;
    std::vector<IndexType> types;
    std::vector<std::string> paths;
    std::vector<std::string> contents;
    // grams[file][type] = every ngram of that type in the file.
    std::vector<std::map<IndexType, std::set<TriGram>>> grams;
};

std::string random_file(std::mt19937 *rng) {
    std::uniform_int_distribution<int> len(16, 300);
    std::uniform_int_distribution<int> sym(0, ALPHABET.size() - 1);
    std::uniform_int_distribution<int> coin(0, 3);
    std::string out;
    int n = len(*rng);
    while (static_cast<int>(out.size()) < n) {
        uint8_t c = ALPHABET[sym(*rng)];
        out.push_back(static_cast<char>(c));
        if (coin(*rng) == 0) {
            // Make wide strings common.
            out.push_back('\0');
        }
    }
    return out;
}

TestDataset build_dataset(const fs::path &dir, const std::string &id,
                          const std::vector<IndexType> &types, int files,
                          std::mt19937 *rng) {
    TestDataset ds;
    ds.id = id;
    ds.types = types;
    DatasetBuilder builder(BuilderType::FLAT, types);
    for (int i = 0; i < files; i++) {
        std::string path = (dir / (id + "_" + std::to_string(i))).string();
        std::string data = random_file(rng);
        std::ofstream(path, std::ios::binary) << data;
        builder.index(path);
        std::map<IndexType, std::set<TriGram>> g;
        for (IndexType t : types) {
            auto &set = g[t];
            get_generator_for(t)(reinterpret_cast<const uint8_t *>(data.data()),
                                 data.size(),
                                 [&set](TriGram gram) { set.insert(gram); });
        }
        ds.paths.push_back(path);
        ds.contents.push_back(data);
        ds.grams.push_back(std::move(g));
    }
    builder.save(dir, "set." + id + ".db.ursa");
    return ds;
}

bool oracle_match(const Query &plan,
                  const std::map<IndexType, std::set<TriGram>> &grams) {
    switch (plan.get_type()) {
        case QueryType::PRIMITIVE: {
            PrimitiveQuery p = plan.as_ngram();
            return grams.at(p.itype).count(p.trigram) != 0;
        }
        case QueryType::AND:
            for (const auto &q : plan.as_queries()) {
                if (!oracle_match(q, grams)) {
                    return false;
                }
            }
            return true;
        case QueryType::OR:
            for (const auto &q : plan.as_queries()) {
                if (oracle_match(q, grams)) {
                    return true;
                }
            }
            return false;
        case QueryType::MIN_OF: {
            uint32_t hits = 0;
            for (const auto &q : plan.as_queries()) {
                hits += oracle_match(q, grams) ? 1 : 0;
            }
            return hits >= plan.as_count();
        }
    }
    throw std::runtime_error("unexpected query type");
}

// A literal cut from a random file, sometimes with wildcards, alternatives
// or a changed byte, so that some literals match and some do not.
Query random_literal(const std::vector<TestDataset> &sets, std::mt19937 *rng) {
    const TestDataset *picked = nullptr;
    while (picked == nullptr || picked->contents.empty()) {
        picked = &sets[(*rng)() % sets.size()];
    }
    const auto &ds = *picked;
    const std::string &data = ds.contents[(*rng)() % ds.contents.size()];
    int len = 3 + (*rng)() % 14;
    len = std::min<int>(len, data.size());
    int start = (*rng)() % (data.size() - len + 1);
    bool wide = (*rng)() % 5 == 0;
    QString out;
    for (int i = start; i < start + len; i++) {
        uint8_t c = data[i];
        switch ((*rng)() % 16) {
            case 0:
                out.emplace_back(QToken::wildcard());
                break;
            case 1:
                out.emplace_back(QToken::high_wildcard(c & 0x0f));
                break;
            case 2:
                out.emplace_back(QToken::low_wildcard(c & 0xf0));
                break;
            case 3:
                out.emplace_back(QToken::with_values(
                    {c, ALPHABET[(*rng)() % ALPHABET.size()]}));
                break;
            case 4:
                out.emplace_back(
                    QToken::single(ALPHABET[(*rng)() % ALPHABET.size()]));
                break;
            default:
                out.emplace_back(QToken::single(c));
        }
        if (wide) {
            out.emplace_back(QToken::single(0));
        }
    }
    return q(std::move(out));
}

Query random_query(const std::vector<TestDataset> &sets, int depth,
                   std::mt19937 *rng) {
    if (depth == 0 || (*rng)() % 3 == 0) {
        return random_literal(sets, rng);
    }
    int n = 1 + (*rng)() % 6;
    std::vector<Query> children;
    children.reserve(n);
    for (int i = 0; i < n; i++) {
        children.emplace_back(random_query(sets, depth - 1, rng));
    }
    switch ((*rng)() % 3) {
        case 0:
            return q_and(std::move(children));
        case 1:
            return q_or(std::move(children));
        default:
            return q_min_of((*rng)() % (n + 2), std::move(children));
    }
}

}  // namespace

TEST_CASE("planned queries match a brute-force oracle", "[planner]") {
    fs::path dir = fs::temp_directory_path() /
                   ("ursa_test_planner_" + std::to_string(::getpid()));
    fs::remove_all(dir);
    fs::create_directories(dir);
    std::mt19937 rng(20261205);

    // Two datasets share their types (one lists them in another order), so
    // a plan is reused; the others each need their own plan. One dataset has
    // no files, and two carry a taint.
    using T = IndexType;
    struct Layout {
        std::vector<IndexType> types;
        int files;
        bool tainted;
    };
    std::vector<Layout> layouts = {
        {{T::GRAM3, T::TEXT4}, 40, false},
        {{T::GRAM3, T::TEXT4}, 40, true},
        {{T::GRAM3, T::HASH4, T::WIDE8}, 40, false},
        {{T::GRAM3, T::TEXT4, T::HASH4, T::WIDE8}, 40, true},
        {{T::WIDE8}, 40, false},
        {{T::TEXT4, T::GRAM3}, 40, false},
        {{T::GRAM3, T::HASH4}, 0, false},
    };
    std::vector<TestDataset> sets;
    std::vector<std::unique_ptr<OnDiskDataset>> owned;
    std::vector<const OnDiskDataset *> datasets;
    for (size_t i = 0; i < layouts.size(); i++) {
        std::string id = "0000000" + std::to_string(i);
        sets.emplace_back(
            build_dataset(dir, id, layouts[i].types, layouts[i].files, &rng));
        owned.emplace_back(
            std::make_unique<OnDiskDataset>(dir, "set." + id + ".db.ursa"));
        if (layouts[i].tainted) {
            owned.back()->toggle_taint("t");
            sets.back().tainted = true;
        }
        datasets.push_back(owned.back().get());
    }
    DatabaseSnapshot snap("db.ursa", dir, DatabaseConfig(), {}, datasets, {});

    int nonempty = 0;
    int everything = 0;
    for (int iter = 0; iter < 3000; iter++) {
        Query query = random_query(sets, 3, &rng);

        // Sometimes filter by taint, sometimes by an explicit dataset list.
        std::set<std::string> taints;
        if (iter % 4 == 1) {
            taints.insert("t");
        }
        std::set<std::string> chosen;
        if (iter % 3 == 2) {
            for (const auto &ds : sets) {
                if (rng() % 2 == 0) {
                    chosen.insert(ds.id);
                }
            }
        }

        std::vector<std::string> expected;
        for (const auto &ds : sets) {
            if ((!taints.empty() && !ds.tainted) ||
                (!chosen.empty() && chosen.count(ds.id) == 0)) {
                continue;
            }
            std::unordered_set<IndexType> types(ds.types.begin(),
                                                ds.types.end());
            // The old path: plan separately for every dataset.
            Query plan = query.plan(types);
            Query optimised = q_optimize(query.plan(types));
            if (!ds.paths.empty() && optimised.get_type() == QueryType::AND &&
                optimised.as_queries().empty()) {
                // Matches everything: runs the whole-dataset name path.
                everything += 1;
            }
            for (size_t f = 0; f < ds.paths.size(); f++) {
                if (oracle_match(plan, ds.grams[f])) {
                    expected.push_back(ds.paths[f]);
                }
            }
        }

        TaskSpec spec(1, "", "", 0, {});
        Task task(&spec);
        InMemoryResultWriter out;
        snap.execute(query, taints, chosen, &task, &out);
        std::vector<std::string> got = out.get();

        std::sort(expected.begin(), expected.end());
        std::sort(got.begin(), got.end());
        INFO("query: " << query);
        REQUIRE(got == expected);
        nonempty += expected.empty() ? 0 : 1;
    }
    REQUIRE(everything > 0);
    // The generator must produce a useful mix, not all-empty results.
    REQUIRE(nonempty > 1000);
    fs::remove_all(dir);
}
