#include "NetworkService.h"

#include <stdexcept>
#include <thread>

#include "Environment.h"
#include "libursa/Daemon.h"
#include "libursa/DatabaseUpgrader.h"
#include "libursa/QueryParser.h"
#include "libursa/Responses.h"
#include "libursa/ZHelpers.h"
#include "spdlog/spdlog.h"

static constexpr std::string_view kFallbackError =
    R"({"error":{"message":"can't serialize response","retry":false},"type":"error"})";

static std::string_view build_error_reply(const char *prefix,
                                          const char *detail, bool retry,
                                          std::string &buf) noexcept {
    try {
        std::string msg = prefix;
        if (detail != nullptr && *detail != '\0') {
            msg += detail;
        }
        buf = Response::error(msg, retry).to_string();
        return buf;
    } catch (const std::exception &e) {
        spdlog::error("Failed to serialize error reply: {}", e.what());
    } catch (...) {
        spdlog::error("Failed to serialize error reply");
    }
    return kFallbackError;
}

static void send_frontend_reply(zmq::socket_t *frontend,
                                std::string_view client_addr,
                                std::string_view reply) {
    s_send(frontend, client_addr, ZMQTRACE, ZMQ_SNDMORE);
    s_send_padding(frontend, ZMQTRACE, ZMQ_SNDMORE);
    s_send(frontend, reply, ZMQTRACE);
}

[[noreturn]] void WorkerContext::operator()() {
    zmq::socket_t worker(*context, ZMQ_REQ);

    worker.setsockopt(ZMQ_IDENTITY, identity.c_str(), identity.length());
    worker.connect(BACKEND_ENDPOINT);

    //  Tell backend we're ready for work
    s_send<NetAction>(&worker, NetAction::Ready, ZMQTRACE);

    for (;;) {
        //  Read and save all frames until we get an empty frame
        //  In this example there is only 1 but it could be more
        auto address{s_recv<std::string>(&worker, ZMQTRACE)};

        s_recv_padding(&worker, ZMQTRACE);

        //  Get request, send reply
        auto request{s_recv<std::string>(&worker, ZMQTRACE)};
        if (!task.has_value()) {
            throw std::logic_error("worker started without a task");
        }
        Task &current = *task;
        spdlog::info("TASK: start [{}]: {}", current.spec().id(), request);

        // Note: optionally add funny metadata to response here (like request
        // time, assigned worker, etc)
        std::string s;
        std::string_view reply_view;
        try {
            Response response = dispatch_command_safe(request, &current, &snap);
            s = response.to_string();
            reply_view = s;
        } catch (const std::exception &e) {
            // Report it instead of terminating the daemon. The client never
            // sees this response, so don't commit the task's changes either:
            // for example, an iterator must not advance past the files that
            // were not delivered.
            spdlog::error("Task {} failed: can't serialize response: {}",
                          current.spec().id(), e.what());
            current.discard_changes();
            reply_view = build_error_reply(
                "can't serialize response: ", e.what(), false, s);
        } catch (...) {
            spdlog::error("Task {} failed: can't serialize response",
                          current.spec().id());
            current.discard_changes();
            reply_view = build_error_reply("can't serialize response", nullptr,
                                           false, s);
        }

        s_send<NetAction>(&worker, NetAction::Response, ZMQTRACE, ZMQ_SNDMORE);
        s_send_padding(&worker, ZMQTRACE, ZMQ_SNDMORE);
        s_send(&worker, address, ZMQTRACE, ZMQ_SNDMORE);
        s_send_padding(&worker, ZMQTRACE, ZMQ_SNDMORE);
        s_send(&worker, reply_view, ZMQTRACE);
    }
}

void NetworkService::run() {
    uint64_t num_workers = db.config().get(ConfigKey::database_workers());
    for (uint64_t worker_no = 0; worker_no < num_workers; worker_no++) {
        std::string identity = std::to_string(worker_no);
        wctxs[identity] = std::make_unique<WorkerContext>(
            identity, db.snapshot(), nullptr, &context);
        std::thread thread(std::ref(*wctxs[identity].get()));
        thread.detach();
    }

    //  Logic of LRU loop
    //  - Poll backend always, frontend only if 1+ worker ready
    //  - If worker replies, queue worker as ready and forward reply
    //    to client if necessary
    //  - If client requests, pop next worker and send request to it
    //
    //  A very simple queue structure with known max size

    for (;;) {
        //  Initialize poll set
        //  Always poll for worker activity on backend
        //  Poll front-end only if we have available workers
        zmq::pollitem_t items[] = {
            {static_cast<void *>(backend), 0, ZMQ_POLLIN, 0},
            {static_cast<void *>(frontend), 0, ZMQ_POLLIN, 0}};
        if (!worker_queue.empty()) {
            zmq::poll(&items[0], 2, -1);
        } else {
            zmq::poll(&items[0], 1, -1);
        }

        //  Handle worker activity on backend
        if ((items[0].revents & ZMQ_POLLIN) != 0) {
            poll_backend();
        }
        if ((items[1].revents & ZMQ_POLLIN) != 0) {
            poll_frontend();
        }
    }
}

void NetworkService::commit_task(WorkerContext *wctx) {
    uint64_t task_ms = get_milli_timestamp() - wctx->task->spec().epoch_ms();
    spdlog::info("TASK: done [{}] (in {}ms)", wctx->task->spec().id(), task_ms);

    db.commit_task(wctx->task->spec(), wctx->task->changes());
    wctx->task = std::nullopt;
}

void NetworkService::handle_response(WorkerContext *wctx) {
    s_recv_padding(&backend, ZMQTRACE);

    auto client_addr{s_recv<std::string>(&backend, ZMQTRACE)};

    s_recv_padding(&backend, ZMQTRACE);

    auto reply{s_recv<std::string>(&backend, ZMQTRACE)};

    // The client may only learn about the result once the task's changes
    // are durable. If they can't be committed, report an error instead.
    // commit_task releases the task spec even when it throws, so keep the id.
    if (!wctx->task.has_value()) {
        throw std::runtime_error("response from a worker with no task");
    }
    const uint64_t task_id = wctx->task->spec().id();
    std::string_view reply_view = reply;
    std::string err_buf;
    try {
        commit_task(wctx);
    } catch (const std::exception &e) {
        spdlog::error("TASK: commit failed [{}]: {}", task_id, e.what());
        wctx->task = std::nullopt;
        reply_view =
            build_error_reply("Commit failed: ", e.what(), false, err_buf);
    }

    send_frontend_reply(&frontend, client_addr, reply_view);

    std::set<DatabaseSnapshot *> working_snapshots;

    for (const auto &p : wctxs) {
        if (p.second->task != std::nullopt) {
            working_snapshots.insert(&p.second->snap);
        }
    }

    try {
        db.collect_garbage(working_snapshots);
    } catch (const std::exception &e) {
        spdlog::error("Garbage collection failed: {}", e.what());
    }
}

void NetworkService::poll_backend() {
    //  Queue worker address for LRU routing
    auto worker_addr{s_recv<std::string>(&backend, ZMQTRACE)};
    WorkerContext *wctx = wctxs.at(worker_addr).get();

    s_recv_padding(&backend, ZMQTRACE);

    auto resp_type{s_recv<NetAction>(&backend, ZMQTRACE)};

    switch (resp_type) {
        case NetAction::Response:
            worker_queue.push(worker_addr);
            handle_response(wctx);
            break;
        case NetAction::Ready:
            worker_queue.push(worker_addr);
            break;
    }
}

// Receives every frame of one message. Never leaves a partial message in
// the socket, so a malformed client can't desynchronise the framing.
static std::vector<std::string> recv_all_frames(zmq::socket_t *socket) {
    std::vector<std::string> frames;
    while (true) {
        auto frame{s_recv_raw(socket)};
        if (!frame.has_value()) {
            break;
        }
        frames.push_back(std::move(*frame));
        int more = 0;
        size_t more_size = sizeof(more);
        socket->getsockopt(ZMQ_RCVMORE, &more, &more_size);
        if (more == 0) {
            break;
        }
    }
    return frames;
}

void NetworkService::poll_frontend() {
    //  Now get next client request, route to LRU worker
    //  Client request is [address][empty][request]
    std::vector<std::string> frames = recv_all_frames(&frontend);
    if (frames.size() != 3 || !frames[1].empty()) {
        spdlog::warn("Dropping malformed request ({} frames)", frames.size());
        if (!frames.empty()) {
            std::string err_buf;
            std::string_view err =
                build_error_reply("Malformed request", nullptr, false, err_buf);
            // Best effort error reply. ROUTER drops it if the peer is gone.
            s_try_send(&frontend, frames[0], ZMQ_SNDMORE);
            s_send_raw(&frontend, std::string_view{}, ZMQ_SNDMORE);
            s_try_send(&frontend, err, 0);
        }
        return;
    }
    std::string client_addr = std::move(frames[0]);
    std::string request = std::move(frames[2]);

    std::vector<DatabaseLock> locks;
    DatabaseSnapshot snapshot = db.snapshot();

    try {
        Command cmd{parse_command(request)};
        locks = std::move(dispatch_locks(cmd, &snapshot));
    } catch (const std::exception &err) {
        std::string err_buf;
        std::string_view reply =
            build_error_reply("Parse error: ", err.what(), false, err_buf);
        send_frontend_reply(&frontend, client_addr, reply);
        return;
    }

    TaskSpec *spec = nullptr;
    try {
        spec = db.allocate_task(request, client_addr, locks);
    } catch (const std::exception &err) {
        std::string err_buf;
        std::string_view reply = build_error_reply(
            "Can't acquire lock, try again later", nullptr, true, err_buf);
        send_frontend_reply(&frontend, client_addr, reply);
        return;
    }

    Task task{Task(spec)};

    std::string worker_addr = worker_queue.front();
    worker_queue.pop();
    WorkerContext *wctx = wctxs.at(worker_addr).get();
    wctx->task = std::move(task);
    wctx->snap = std::move(snapshot);

    s_send(&backend, worker_addr, ZMQTRACE, ZMQ_SNDMORE);
    s_send_padding(&backend, ZMQTRACE, ZMQ_SNDMORE);
    s_send(&backend, client_addr, ZMQTRACE, ZMQ_SNDMORE);
    s_send_padding(&backend, ZMQTRACE, ZMQ_SNDMORE);
    s_send(&backend, request, ZMQTRACE);
}

void print_usage_and_exit() {
    puts("Usage:");
    puts("    ursadb database-file [bind-address]");
    puts("       -v     Enable verbose output (debug messages)");
    exit(1);
}

// Main entry point of the system!
int main(int argc, char *argv[]) {
    if (argc < 2) {
        print_usage_and_exit();
    }

    spdlog::info("UrsaDB v{}", get_version_string());

    fix_rlimit();

    try {
        bool enable_debug = false;
        const char *db_file = NULL;
        const char *bind_address = NULL;
        for (int i = 1; i < argc; i++) {
            if (std::string("-v") == argv[i]) {
                enable_debug = true;
            } else if (db_file == NULL) {
                db_file = argv[i];  // first positional arg
            } else if (bind_address == NULL) {
                bind_address = argv[i];
            } else {
                spdlog::error("Too many positional arguments.");
                print_usage_and_exit();
            }
        }

        if (db_file == NULL) {
            print_usage_and_exit();
        } else if (bind_address == NULL) {
            bind_address = "tcp://127.0.0.1:9281";
        }

        if (enable_debug) {
            spdlog::set_level(spdlog::level::debug);
            spdlog::debug("Debug logging enabled");
        }

        // Upgrade the database named on the command line. That's not always
        // argv[1], `ursadb -v db.ursa` is valid too.
        migrate_version(db_file);

        Database db(db_file);
        spdlog::info("BIND: {}", bind_address);
        NetworkService service(db, bind_address);
        service.run();
    } catch (const std::runtime_error &ex) {
        spdlog::error("Runtime error: {}", ex.what());
        return 1;
    } catch (const json::exception &ex) {
        spdlog::error("JSON error: {}", ex.what());
        return 1;
    } catch (const zmq::error_t &ex) {
        spdlog::error("ZeroMQ error: {}", ex.what());
        return 1;
    } catch (...) {
        spdlog::error("Unexpected fatal error.");
        return 1;
    }

    return 0;
}
