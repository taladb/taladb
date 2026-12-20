#include "TalaDBHostObject.h"

#include <algorithm>
#include <memory>
#include <cmath>
#include <cstring>
#include <limits>
#include <stdexcept>
#include <string>
#include <type_traits>
#include <vector>

using namespace facebook::jsi;

namespace taladb {

namespace {

// Read the error string set by the most recent FFI call. Safe to call even
// when no error has been set — returns an empty string in that case.
std::string lastError() {
    const char *msg = taladb_last_error();
    return msg ? std::string(msg) : std::string();
}

// Build a JSError with the FFI last-error message appended.
JSError ffiError(Runtime &rt, const char *prefix) {
    std::string msg = prefix;
    std::string last = lastError();
    if (!last.empty()) {
        msg += ": ";
        msg += last;
    }
    return JSError(rt, msg);
}

// A JS string for a `const char *` parameter of the C API. `c_str()` ends the
// string at its first NUL, so "notes\0x" would silently address collection
// "notes". Refuse such a string instead of truncating it (v0.13.4 M4, E-10).
// A non-string is refused too: `Value::getString` on one is undefined
// behaviour in release builds of JSI.
std::string cArg(Runtime &rt, const Value &v, const char *what) {
    if (!v.isString()) {
        throw JSError(rt, std::string(what) + " must be a string");
    }
    std::string s = v.getString(rt).utf8(rt);
    if (s.find('\0') != std::string::npos) {
        throw JSError(rt, std::string(what) + " must not contain a NUL character");
    }
    return s;
}

// Convert a JS number to an unsigned integer for the C API. A C++ cast from a
// double is undefined behaviour for NaN, an infinity, or a value whose integer
// part does not fit the target, so those are refused with a JS error. Every
// other number converts exactly as the cast did: fractions truncate toward
// zero, so -0.5 and 0.5 both give 0.
template <typename T>
T toUnsigned(Runtime &rt, const Value &v, const char *what) {
    static_assert(std::is_unsigned<T>::value, "unsigned targets only");
    if (!v.isNumber()) {
        throw JSError(rt, std::string(what) + " must be a number");
    }
    const double d = v.getNumber();
    // 2^digits is exact in a double, and the integer part of every double below
    // it fits T. The comparisons are false for NaN.
    const double limit = std::ldexp(1.0, std::numeric_limits<T>::digits);
    if (!(d > -1.0 && d < limit)) {
        throw JSError(rt, std::string(what) + " must be a non-negative integer below 2^" +
                              std::to_string(std::numeric_limits<T>::digits));
    }
    return static_cast<T>(d);
}

// A double outside float's finite range has no float to convert to (undefined
// behaviour in C++). NaN and the infinities convert as before.
float toFloat(Runtime &rt, double d) {
    if (std::isfinite(d) && std::fabs(d) > static_cast<double>(std::numeric_limits<float>::max())) {
        throw JSError(rt, "query vector value is outside the 32-bit float range");
    }
    return static_cast<float>(d);
}

} // namespace

// ---------------------------------------------------------------------------
// Constructor / Destructor
// ---------------------------------------------------------------------------

TalaDBHostObject::TalaDBHostObject(TalaDbHandle *db) : db_(db) {}

TalaDBHostObject::~TalaDBHostObject() {
    // Best-effort lifecycle cleanup (the JS object was collected, or the
    // runtime is going away): nothing can receive an error here, and a
    // destructor must not throw. An application that needs to know whether
    // the final flush succeeded calls `close()` explicitly.
    if (db_) {
        taladb_close(db_);
        db_ = nullptr;
    }
}

std::string TalaDBHostObject::closeHandle() {
    TalaDbHandle *db = db_;
    if (!db) {
        return std::string(); // already closed: nothing to report, no stale error
    }
    // Cleared first: whatever `taladb_close` reports, the handle is freed, so
    // no later call may use or close it again.
    db_ = nullptr;
    taladb_close(db);
    // Read on this thread before any other taladb_* call replaces it. Set only
    // when the close-time flush (eventual durability) failed.
    return lastError();
}

// ---------------------------------------------------------------------------
// Static installer
// ---------------------------------------------------------------------------

void TalaDBHostObject::install(Runtime &rt, TalaDbHandle *db) {
    auto hostObject = std::make_shared<TalaDBHostObject>(db);
    auto jsiObject  = Object::createFromHostObject(rt, hostObject);
    rt.global().setProperty(rt, "__TalaDB__", std::move(jsiObject));
}

std::string TalaDBHostObject::uninstall(Runtime &rt) {
    // `close` throws when the database's final flush failed (it is closed
    // regardless). The global is writable from JS, so it may also hold
    // something else whose `close` throws. Neither may escape into the JNI /
    // Objective-C caller: the message is returned instead, and the global is
    // cleared either way.
    std::string error;
    try {
        auto current = rt.global().getProperty(rt, "__TalaDB__");
        if (current.isObject()) {
            auto close = current.getObject(rt).getProperty(rt, "close");
            if (close.isObject() && close.getObject(rt).isFunction(rt)) {
                close.getObject(rt).getFunction(rt).call(rt);
            }
        }
    } catch (const JSError &e) {
        error = e.getMessage();
        if (error.empty()) error = "close failed";
    } catch (const std::exception &e) {
        error = e.what();
        if (error.empty()) error = "close failed";
    }
    try {
        rt.global().setProperty(rt, "__TalaDB__", Value::undefined());
    } catch (const std::exception &e) {
        if (error.empty()) error = e.what();
    }
    return error;
}

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

std::string TalaDBHostObject::stringify(Runtime &rt, const Value &val) {
    auto json    = rt.global().getPropertyAsObject(rt, "JSON");
    auto strFn   = json.getPropertyAsFunction(rt, "stringify");
    auto result  = strFn.call(rt, val);
    if (result.isString()) {
        return result.getString(rt).utf8(rt);
    }
    return "null";
}

Value TalaDBHostObject::parse(Runtime &rt, const std::string &json) {
    auto jsonObj = rt.global().getPropertyAsObject(rt, "JSON");
    auto parseFn = jsonObj.getPropertyAsFunction(rt, "parse");
    return parseFn.call(rt, String::createFromUtf8(rt, json));
}

std::string TalaDBHostObject::valueToFilterJson(Runtime &rt, const Value &val) {
    if (val.isNull() || val.isUndefined()) {
        return "{}";
    }
    return stringify(rt, val);
}

// ---------------------------------------------------------------------------
// Float32Array fast path
// ---------------------------------------------------------------------------

void TalaDBHostObject::extractF32Query(Runtime &rt, const Value &val,
                                       std::vector<float> &out) {
    if (!val.isObject()) {
        throw JSError(rt, "query must be a Float32Array or number[]");
    }
    auto obj = val.getObject(rt);

    // --- Fast path: Float32Array — zero-copy read from the underlying ArrayBuffer ---
    if (obj.isArrayBuffer(rt)) {
        // Raw ArrayBuffer of bytes (length must be a multiple of 4)
        auto ab     = obj.getArrayBuffer(rt);
        size_t size = ab.size(rt);
        if (size % sizeof(float) != 0) {
            throw JSError(rt, "ArrayBuffer length is not a multiple of 4 bytes");
        }
        size_t n = size / sizeof(float);
        out.resize(n);
        if (size != 0) std::memcpy(out.data(), ab.data(rt), size);
        return;
    }

    // Float32Array exposes `.buffer`, `.byteOffset`, `.byteLength`. We read
    // those directly and memcpy from the underlying ArrayBuffer — no JSON,
    // no per-element Value conversion.
    auto arrayBuffer = rt.global().getPropertyAsObject(rt, "ArrayBuffer");
    auto isView = arrayBuffer.getPropertyAsFunction(rt, "isView").call(rt, obj);
    if (isView.isBool() && isView.getBool()) {
        auto float32 = rt.global().getPropertyAsFunction(rt, "Float32Array");
        if (obj.instanceOf(rt, float32)) {
            auto buf      = obj.getPropertyAsObject(rt, "buffer");
            auto ab       = buf.getArrayBuffer(rt);
            auto offsetV  = obj.getProperty(rt, "byteOffset");
            auto lengthV  = obj.getProperty(rt, "byteLength");
            auto checkedSize = [&rt](const Value &v) -> size_t {
                if (!v.isNumber()) throw JSError(rt, "invalid typed-array byte range");
                double n = v.getNumber();
                if (!std::isfinite(n) || n < 0 || std::floor(n) != n ||
                    n >= static_cast<double>(std::numeric_limits<size_t>::max())) {
                    throw JSError(rt, "invalid typed-array byte range");
                }
                return static_cast<size_t>(n);
            };
            size_t offset = checkedSize(offsetV);
            size_t length = checkedSize(lengthV);
            if (offset > ab.size(rt) || length > ab.size(rt) - offset) {
                throw JSError(rt, "typed-array byte range exceeds its buffer");
            }
            if (length % sizeof(float) != 0) {
                throw JSError(rt, "typed-array byteLength is not a multiple of 4");
            }
            size_t n = length / sizeof(float);
            out.resize(n);
            if (length != 0) std::memcpy(out.data(), ab.data(rt) + offset, length);
            return;
        }
        throw JSError(rt, "query typed array must be Float32Array");
    }

    // --- Fallback: number[] — per-element conversion (slow, but correct) ---
    if (obj.isArray(rt)) {
        auto arr   = obj.getArray(rt);
        size_t len = arr.size(rt);
        out.resize(len);
        for (size_t i = 0; i < len; i++) {
            auto v = arr.getValueAtIndex(rt, i);
            if (!v.isNumber()) {
                throw JSError(rt, "query array must contain only numbers");
            }
            out[i] = toFloat(rt, v.getNumber());
        }
        return;
    }

    throw JSError(rt, "query must be a Float32Array, typed array, or number[]");
}

// ---------------------------------------------------------------------------
// Async job → Promise bridge
//
// JSI on RN does not give us a thread-safe way to resolve a Promise from a
// background OS thread. We poll the job handle from the JS thread using
// a bounded timer. The DB work itself runs on the background worker the FFI
// spawned; idle polling yields to rendering instead of spinning on setImmediate.
// ---------------------------------------------------------------------------

Value TalaDBHostObject::awaitJobAsPromise(Runtime &rt, TalaDbJob *job, bool parseAsJson) {
    if (!job) {
        throw ffiError(rt, "failed to start background job");
    }

    auto promiseCtor = rt.global().getPropertyAsFunction(rt, "Promise");

    // The job pointer is owned by the executor closure; we null it out on
    // consumption to prevent double-free.
    auto jobBox = std::shared_ptr<TalaDbJob *>(new TalaDbJob *(job), [](TalaDbJob **slot) {
        if (*slot) taladb_job_cancel(*slot);
        delete slot;
    });

    auto executor = Function::createFromHostFunction(
        rt, PropNameID::forAscii(rt, "taladbJobExecutor"), 2,
        [jobBox, parseAsJson](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
            if (count < 2) {
                return Value::undefined();
            }
            auto resolve = std::make_shared<Function>(args[0].getObject(rt).getFunction(rt));
            auto reject  = std::make_shared<Function>(args[1].getObject(rt).getFunction(rt));

            // `setTimeout` is provided by React Native. Reschedule until the
            // worker thread finishes, then take the result on the JS thread.
            auto timer = rt.global().getPropertyAsFunction(rt, "setTimeout");
            auto timerShared = std::make_shared<Function>(std::move(timer));

            // Only the pending JS tick owns the poller; the callable itself
            // keeps a weak reference so completion releases all JSI captures.
            auto poller = std::make_shared<std::function<void(Runtime &)>>();
            std::weak_ptr<std::function<void(Runtime &)>> weakPoller = poller;
            *poller = [jobBox, resolve, reject, timerShared, weakPoller, parseAsJson](Runtime &rt) {
                TalaDbJob *j = *jobBox;
                if (!j) {
                    return; // already consumed — defensive
                }
                int32_t state = taladb_job_poll(j);
                if (state == 0) {
                    // Still running — reschedule.
                    auto poller = weakPoller.lock();
                    if (!poller) return;
                    auto tick = Function::createFromHostFunction(
                        rt, PropNameID::forAscii(rt, "taladbJobTick"), 0,
                        [poller](Runtime &rt, const Value &, const Value *, size_t) -> Value {
                            (*poller)(rt);
                            return Value::undefined();
                        });
                    timerShared->call(rt, tick, 4.0);
                    return;
                }

                // Done — take the result and clear the job slot.
                char *raw = taladb_job_take_result(j);
                *jobBox = nullptr;

                if (!raw) {
                    std::string last = lastError();
                    auto err = String::createFromUtf8(
                        rt, last.empty() ? "taladb job failed" : last);
                    reject->call(rt, err);
                    return;
                }

                std::string json(raw);
                taladb_free_string(raw);

                if (parseAsJson) {
                    try {
                        resolve->call(rt, parse(rt, json));
                    } catch (const JSError &e) {
                        reject->call(rt, String::createFromUtf8(rt, e.getMessage()));
                    }
                } else {
                    resolve->call(rt, String::createFromUtf8(rt, json));
                }
            };

            (*poller)(rt);
            return Value::undefined();
        });

    return promiseCtor.callAsConstructor(rt, executor);
}

// ---------------------------------------------------------------------------
// Property names advertised to JS
// ---------------------------------------------------------------------------

std::vector<PropNameID> TalaDBHostObject::getPropertyNames(Runtime &rt) {
    std::vector<std::string> names = {
        "insert", "insertMany",
        "find", "findOne",
        "updateOne", "updateMany",
        "deleteOne", "deleteMany",
        "count",
        "aggregate",
        "listCollectionNames",
        "userVersion", "setUserVersion",
        "flush",
        "createIndex", "dropIndex",
        "createCompoundIndex", "dropCompoundIndex",
        "createFtsIndex", "dropFtsIndex",
        "createVectorIndex", "dropVectorIndex", "upgradeVectorIndex",
        "rebuildVectorIndexes",
        "findNearest", "findNearestAsync",
        "searchText", "hybridSearch",
        "findAsync", "callAsync",
        "compact",
        "close",
    };
    std::vector<PropNameID> result;
    result.reserve(names.size());
    for (auto &n : names) {
        result.push_back(PropNameID::forUtf8(rt, n));
    }
    return result;
}

void TalaDBHostObject::set(Runtime &, const PropNameID &, const Value &) {}

// ---------------------------------------------------------------------------
// Property dispatch
// ---------------------------------------------------------------------------

Value TalaDBHostObject::get(Runtime &rt, const PropNameID &propName) {
    auto name = propName.utf8(rt);
    // Each returned function keeps this object alive (see the header).
    auto self = shared_from_this();

    if (name == "callAsync") {
        return Function::createFromHostFunction(rt, PropNameID::forAscii(rt, "callAsync"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "callAsync requires an operation and argument array");
                auto op = cArg(rt, args[0], "operation");
                // A closed object keeps refusing every operation, as before:
                // the handle-less backup operations are reached through
                // `__TalaDBTools__`, never through a closed database.
                if (!self->db_) throw JSError(rt, "failed to start background job: database handle is null");
                // The handle-less backup tools (restore, verify, inspect,
                // status, cancel, removal) are reached only through
                // `__TalaDBTools__`, which applies the platform's policy (iOS:
                // restores excluded from device backup). Only the backup of
                // this database goes through here.
                if (op == "restoreBackup" || op == "verifyBackup" || op == "inspectBackup" ||
                    op == "toolJobStatus" || op == "toolJobCancel" || op == "removeBackupArtifact") {
                    throw JSError(rt, "not a database operation: " + op + " (use the backup tools)");
                }
                auto json = stringify(rt, args[1]);
                TalaDbJob *job = taladb_call_start(self->db_, op.c_str(), json.c_str());
                // Backup operations carry a key; the FFI copied it.
                if (op == "backupToFile" || op == "verifyBackup" || op == "restoreBackup") wipe(json);
                return awaitJobAsPromise(rt, job, true);
            });
    }
    // ------------------------------------------------------------------
    // insert(collection: string, doc: object): string
    // ------------------------------------------------------------------
    if (name == "insert") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "insert"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "insert requires 2 arguments");
                auto col     = cArg(rt, args[0], "collection");
                auto docJson = stringify(rt, args[1]);
                char *result = taladb_insert(self->db_, col.c_str(), docJson.c_str());
                if (!result) throw ffiError(rt, "taladb_insert failed");
                std::string id(result);
                taladb_free_string(result);
                return String::createFromUtf8(rt, id);
            });
    }

    // ------------------------------------------------------------------
    // insertMany(collection: string, docs: object[]): string[]
    // ------------------------------------------------------------------
    if (name == "insertMany") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "insertMany"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "insertMany requires 2 arguments");
                auto col      = cArg(rt, args[0], "collection");
                auto docsJson = stringify(rt, args[1]);
                char *result  = taladb_insert_many(self->db_, col.c_str(), docsJson.c_str());
                if (!result) throw ffiError(rt, "taladb_insert_many failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);
            });
    }

    // ------------------------------------------------------------------
    // find(collection: string, filter: object | null): object[]
    // ------------------------------------------------------------------
    if (name == "find") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "find"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 1) throw JSError(rt, "find requires at least 1 argument");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = count > 1 ? valueToFilterJson(rt, args[1]) : "{}";
                char *result    = taladb_find(self->db_, col.c_str(), filterJson.c_str());
                if (!result) throw ffiError(rt, "taladb_find failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);
            });
    }

    // ------------------------------------------------------------------
    // findOne(collection: string, filter: object | null): object | null
    // ------------------------------------------------------------------
    if (name == "findOne") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "findOne"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 1) throw JSError(rt, "findOne requires at least 1 argument");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = count > 1 ? valueToFilterJson(rt, args[1]) : "{}";
                char *result    = taladb_find_one(self->db_, col.c_str(), filterJson.c_str());
                if (!result) throw ffiError(rt, "taladb_find_one failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);
            });
    }

    // ------------------------------------------------------------------
    // updateOne(collection, filter, update): boolean
    // ------------------------------------------------------------------
    if (name == "updateOne") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "updateOne"), 3,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 3) throw JSError(rt, "updateOne requires 3 arguments");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = stringify(rt, args[1]);
                auto updateJson = stringify(rt, args[2]);
                int32_t res = taladb_update_one(
                    self->db_, col.c_str(), filterJson.c_str(), updateJson.c_str());
                if (res < 0) throw ffiError(rt, "taladb_update_one failed");
                return Value(res == 1);
            });
    }

    // ------------------------------------------------------------------
    // updateMany(collection, filter, update): number
    // ------------------------------------------------------------------
    if (name == "updateMany") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "updateMany"), 3,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 3) throw JSError(rt, "updateMany requires 3 arguments");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = stringify(rt, args[1]);
                auto updateJson = stringify(rt, args[2]);
                int32_t res = taladb_update_many(
                    self->db_, col.c_str(), filterJson.c_str(), updateJson.c_str());
                if (res < 0) throw ffiError(rt, "taladb_update_many failed");
                return Value(static_cast<double>(res));
            });
    }

    // ------------------------------------------------------------------
    // deleteOne(collection, filter): boolean
    // ------------------------------------------------------------------
    if (name == "deleteOne") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "deleteOne"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "deleteOne requires 2 arguments");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = stringify(rt, args[1]);
                int32_t res = taladb_delete_one(self->db_, col.c_str(), filterJson.c_str());
                if (res < 0) throw ffiError(rt, "taladb_delete_one failed");
                return Value(res == 1);
            });
    }

    // ------------------------------------------------------------------
    // deleteMany(collection, filter): number
    // ------------------------------------------------------------------
    if (name == "deleteMany") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "deleteMany"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "deleteMany requires 2 arguments");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = stringify(rt, args[1]);
                int32_t res = taladb_delete_many(self->db_, col.c_str(), filterJson.c_str());
                if (res < 0) throw ffiError(rt, "taladb_delete_many failed");
                return Value(static_cast<double>(res));
            });
    }

    // ------------------------------------------------------------------
    // count(collection, filter): number
    // ------------------------------------------------------------------
    if (name == "count") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "count"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 1) throw JSError(rt, "count requires at least 1 argument");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = count > 1 ? valueToFilterJson(rt, args[1]) : "{}";
                int32_t res = taladb_count(self->db_, col.c_str(), filterJson.c_str());
                if (res < 0) throw ffiError(rt, "taladb_count failed");
                return Value(static_cast<double>(res));
            });
    }

    // ------------------------------------------------------------------
    // aggregate(collection: string, pipeline: object[]): object[]
    // ------------------------------------------------------------------
    if (name == "aggregate") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "aggregate"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "aggregate requires 2 arguments");
                auto col          = cArg(rt, args[0], "collection");
                auto pipelineJson = stringify(rt, args[1]);
                char *result      = taladb_aggregate(self->db_, col.c_str(), pipelineJson.c_str());
                if (!result) throw ffiError(rt, "taladb_aggregate failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);
            });
    }

    // ------------------------------------------------------------------
    // Collection metadata
    // ------------------------------------------------------------------
    if (name == "listCollectionNames") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "listCollectionNames"), 0,
            [self](Runtime &rt, const Value &, const Value *, size_t) -> Value {
                char *result = taladb_list_collection_names(self->db_);
                if (!result) throw ffiError(rt, "taladb_list_collection_names failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);  // JSON array → JS string[]
            });
    }

    // ------------------------------------------------------------------
    // Application migrations — userVersion / setUserVersion
    // ------------------------------------------------------------------
    if (name == "userVersion") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "userVersion"), 0,
            [self](Runtime &rt, const Value &, const Value *, size_t) -> Value {
                int64_t v = taladb_user_version(self->db_);
                if (v < 0) throw ffiError(rt, "taladb_user_version failed");
                return Value(static_cast<double>(v));
            });
    }

    if (name == "setUserVersion") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "setUserVersion"), 1,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 1) throw JSError(rt, "setUserVersion requires 1 argument");
                uint32_t version = toUnsigned<uint32_t>(rt, args[0], "version");
                if (taladb_set_user_version(self->db_, version) < 0)
                    throw ffiError(rt, "taladb_set_user_version failed");
                return Value::undefined();
            });
    }

    if (name == "flush") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "flush"), 0,
            [self](Runtime &rt, const Value &, const Value *, size_t) -> Value {
                if (taladb_flush(self->db_) < 0) throw ffiError(rt, "taladb_flush failed");
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // createIndex / dropIndex / createFtsIndex / dropFtsIndex
    // ------------------------------------------------------------------
    if (name == "createIndex" || name == "dropIndex" ||
        name == "createFtsIndex" || name == "dropFtsIndex") {
        return Function::createFromHostFunction(
            rt, PropNameID::forUtf8(rt, name), 2,
            [self, name](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, (name + " requires 2 arguments").c_str());
                auto col   = cArg(rt, args[0], "collection");
                auto field = cArg(rt, args[1], "field");
                int32_t res;
                if      (name == "createIndex")    res = taladb_create_index    (self->db_, col.c_str(), field.c_str());
                else if (name == "dropIndex")      res = taladb_drop_index      (self->db_, col.c_str(), field.c_str());
                else if (name == "createFtsIndex") res = taladb_create_fts_index(self->db_, col.c_str(), field.c_str());
                else                               res = taladb_drop_fts_index  (self->db_, col.c_str(), field.c_str());
                if (res < 0) throw ffiError(rt, (name + " failed").c_str());
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // createCompoundIndex / dropCompoundIndex(collection, fields: string[]): void
    // ------------------------------------------------------------------
    if (name == "createCompoundIndex" || name == "dropCompoundIndex") {
        return Function::createFromHostFunction(
            rt, PropNameID::forUtf8(rt, name), 2,
            [self, name](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, (name + " requires 2 arguments").c_str());
                auto col        = cArg(rt, args[0], "collection");
                auto fieldsJson = stringify(rt, args[1]);   // string[] → JSON array
                int32_t res = name == "createCompoundIndex"
                    ? taladb_create_compound_index(self->db_, col.c_str(), fieldsJson.c_str())
                    : taladb_drop_compound_index(self->db_, col.c_str(), fieldsJson.c_str());
                if (res < 0) throw ffiError(rt, (name + " failed").c_str());
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // createVectorIndex(collection, field, dimensions, opts?): void
    //   opts: { metric?: 'cosine'|'dot'|'euclidean', hnsw?: HnswOptions }
    // ------------------------------------------------------------------
    if (name == "createVectorIndex") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "createVectorIndex"), 4,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 3) throw JSError(rt, "createVectorIndex requires (collection, field, dimensions, opts?)");
                auto col   = cArg(rt, args[0], "collection");
                auto field = cArg(rt, args[1], "field");
                size_t dims = toUnsigned<size_t>(rt, args[2], "dimensions");

                std::string metricStr;
                std::string hnswJson;
                const char *metricPtr = nullptr;
                const char *hnswPtr   = nullptr;
                if (count > 3 && args[3].isObject()) {
                    auto opts = args[3].getObject(rt);
                    if (opts.hasProperty(rt, "metric")) {
                        auto m = opts.getProperty(rt, "metric");
                        if (m.isString()) {
                            metricStr = cArg(rt, m, "metric");
                            metricPtr = metricStr.c_str();
                        }
                    }
                    if (opts.hasProperty(rt, "hnsw")) {
                        auto h = opts.getProperty(rt, "hnsw");
                        if (h.isObject()) {
                            hnswJson = stringify(rt, h);
                            hnswPtr  = hnswJson.c_str();
                        }
                    }
                }

                int32_t res = taladb_create_vector_index(
                    self->db_, col.c_str(), field.c_str(), dims, metricPtr, hnswPtr);
                if (res < 0) throw ffiError(rt, "taladb_create_vector_index failed");
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // dropVectorIndex(collection, field): void
    // ------------------------------------------------------------------
    if (name == "dropVectorIndex") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "dropVectorIndex"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "dropVectorIndex requires 2 arguments");
                auto col   = cArg(rt, args[0], "collection");
                auto field = cArg(rt, args[1], "field");
                int32_t res = taladb_drop_vector_index(self->db_, col.c_str(), field.c_str());
                if (res < 0) throw ffiError(rt, "taladb_drop_vector_index failed");
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // upgradeVectorIndex(collection, field): void
    // ------------------------------------------------------------------
    if (name == "upgradeVectorIndex") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "upgradeVectorIndex"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "upgradeVectorIndex requires 2 arguments");
                auto col   = cArg(rt, args[0], "collection");
                auto field = cArg(rt, args[1], "field");
                int32_t res = taladb_upgrade_vector_index(self->db_, col.c_str(), field.c_str());
                if (res < 0) throw ffiError(rt, "taladb_upgrade_vector_index failed");
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // rebuildVectorIndexes(): void
    //
    // Warms every HNSW graph in the database. The graphs are memory-only, so
    // without this findNearest silently degrades to an exact linear scan for
    // the whole process lifetime. Scans every indexed vector — call it once at
    // startup, off the first frame.
    // ------------------------------------------------------------------
    if (name == "rebuildVectorIndexes") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "rebuildVectorIndexes"), 0,
            [self](Runtime &rt, const Value &, const Value *, size_t) -> Value {
                int32_t res = taladb_rebuild_hnsw_indexes(self->db_);
                if (res < 0) throw ffiError(rt, "taladb_rebuild_hnsw_indexes failed");
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // findNearest(collection, field, query, topK, filter?): { document, score }[]
    //   query — Float32Array (preferred, zero-copy) or number[]
    // ------------------------------------------------------------------
    if (name == "findNearest") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "findNearest"), 5,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 4) throw JSError(rt, "findNearest requires (collection, field, query, topK, filter?)");
                auto col   = cArg(rt, args[0], "collection");
                auto field = cArg(rt, args[1], "field");
                std::vector<float> qbuf;
                extractF32Query(rt, args[2], qbuf);
                size_t topK = toUnsigned<size_t>(rt, args[3], "topK");
                std::string filterJson = count > 4
                    ? valueToFilterJson(rt, args[4])
                    : std::string();
                const char *filterPtr = count > 4 ? filterJson.c_str() : nullptr;

                char *result = taladb_find_nearest(
                    self->db_, col.c_str(), field.c_str(),
                    qbuf.data(), qbuf.size(), topK, filterPtr);
                if (!result) throw ffiError(rt, "taladb_find_nearest failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);
            });
    }

    // ------------------------------------------------------------------
    // findNearestAsync(...) → Promise<{ document, score }[]>
    //   Runs on a background thread. JS thread polls via a bounded timer.
    // ------------------------------------------------------------------
    if (name == "findNearestAsync") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "findNearestAsync"), 5,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 4) throw JSError(rt, "findNearestAsync requires (collection, field, query, topK, filter?)");
                auto col   = cArg(rt, args[0], "collection");
                auto field = cArg(rt, args[1], "field");
                std::vector<float> qbuf;
                extractF32Query(rt, args[2], qbuf);
                size_t topK = toUnsigned<size_t>(rt, args[3], "topK");
                std::string filterJson = count > 4
                    ? valueToFilterJson(rt, args[4])
                    : std::string();
                const char *filterPtr = count > 4 ? filterJson.c_str() : nullptr;

                TalaDbJob *job = taladb_find_nearest_start(
                    self->db_, col.c_str(), field.c_str(),
                    qbuf.data(), qbuf.size(), topK, filterPtr);
                return awaitJobAsPromise(rt, job, /*parseAsJson=*/true);
            });
    }

    // ------------------------------------------------------------------
    // searchText(collection, field, query, topK, filter?, options?)
    //   → { document, score }[]
    // ------------------------------------------------------------------
    if (name == "searchText") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "searchText"), 6,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 4) throw JSError(rt, "searchText requires (collection, field, query, topK, filter?, options?)");
                auto col   = cArg(rt, args[0], "collection");
                auto field = cArg(rt, args[1], "field");
                auto query = cArg(rt, args[2], "query");
                size_t topK = toUnsigned<size_t>(rt, args[3], "topK");

                std::string filterJson = count > 4 ? valueToFilterJson(rt, args[4]) : std::string();
                const char *filterPtr = count > 4 && !args[4].isNull() && !args[4].isUndefined()
                    ? filterJson.c_str() : nullptr;
                std::string optionsJson = count > 5 && args[5].isObject() ? stringify(rt, args[5]) : std::string();
                const char *optionsPtr = !optionsJson.empty() ? optionsJson.c_str() : nullptr;

                char *result = taladb_search_text(
                    self->db_, col.c_str(), field.c_str(), query.c_str(), topK, filterPtr, optionsPtr);
                if (!result) throw ffiError(rt, "taladb_search_text failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);
            });
    }

    // ------------------------------------------------------------------
    // hybridSearch(collection, textField, text, vectorField, vector, topK,
    //              filter?, options?) → { document, score, textRank, vectorRank }[]
    //   vector — Float32Array (preferred, zero-copy) or number[]
    // ------------------------------------------------------------------
    if (name == "hybridSearch") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "hybridSearch"), 8,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 6) throw JSError(rt, "hybridSearch requires (collection, textField, text, vectorField, vector, topK, filter?, options?)");
                auto col   = cArg(rt, args[0], "collection");
                auto tf    = cArg(rt, args[1], "textField");
                auto text  = cArg(rt, args[2], "text");
                auto vf    = cArg(rt, args[3], "vectorField");
                std::vector<float> vbuf;
                extractF32Query(rt, args[4], vbuf);
                size_t topK = toUnsigned<size_t>(rt, args[5], "topK");

                std::string filterJson = count > 6 ? valueToFilterJson(rt, args[6]) : std::string();
                const char *filterPtr = count > 6 && !args[6].isNull() && !args[6].isUndefined()
                    ? filterJson.c_str() : nullptr;
                std::string optionsJson = count > 7 && args[7].isObject() ? stringify(rt, args[7]) : std::string();
                const char *optionsPtr = !optionsJson.empty() ? optionsJson.c_str() : nullptr;

                char *result = taladb_hybrid_search(
                    self->db_, col.c_str(), tf.c_str(), text.c_str(), vf.c_str(),
                    vbuf.data(), vbuf.size(), topK, filterPtr, optionsPtr);
                if (!result) throw ffiError(rt, "taladb_hybrid_search failed");
                std::string json(result);
                taladb_free_string(result);
                return parse(rt, json);
            });
    }

    // ------------------------------------------------------------------
    // findAsync(collection, filter?) → Promise<object[]>
    // ------------------------------------------------------------------
    if (name == "findAsync") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "findAsync"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 1) throw JSError(rt, "findAsync requires at least 1 argument");
                auto col        = cArg(rt, args[0], "collection");
                auto filterJson = count > 1 ? valueToFilterJson(rt, args[1]) : std::string("{}");
                TalaDbJob *job = taladb_find_start(self->db_, col.c_str(), filterJson.c_str());
                return awaitJobAsPromise(rt, job, /*parseAsJson=*/true);
            });
    }

    // ------------------------------------------------------------------
    // compact(): void
    // ------------------------------------------------------------------
    if (name == "compact") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "compact"), 0,
            [self](Runtime &rt, const Value &, const Value *, size_t) -> Value {
                int32_t res = taladb_compact(self->db_);
                if (res < 0) throw ffiError(rt, "taladb_compact failed");
                return Value::undefined();
            });
    }

    // ------------------------------------------------------------------
    // close(): void
    //
    // Closes the database and releases its file lock. Under eventual
    // durability the final flush can fail; the database is closed anyway and
    // the failure is thrown, because writes since the last successful flush
    // may not be durable. A second close is a no-op that succeeds.
    // ------------------------------------------------------------------
    if (name == "close") {
        return Function::createFromHostFunction(
            rt, PropNameID::forAscii(rt, "close"), 0,
            [self](Runtime &rt, const Value &, const Value *, size_t) -> Value {
                std::string error = self->closeHandle();
                if (!error.empty()) {
                    throw JSError(rt, "taladb_close failed (the database is closed): " + error);
                }
                return Value::undefined();
            });
    }

    return Value::undefined();
}

// ---------------------------------------------------------------------------
// TalaDBToolsHostObject — handle-less backup operations (v0.14.0 M4-B)
// ---------------------------------------------------------------------------

void wipe(std::string &s) {
    volatile char *p = s.empty() ? nullptr : &s[0];
    for (size_t i = 0; i < s.size(); ++i) p[i] = 0;
    s.clear();
}

namespace {

// The operations this object may start. The FFI enforces the same list for
// a NULL handle (ADR-010); this keeps the JS surface to exactly these.
bool isToolJobOp(const std::string &op) {
    return op == "inspectBackup" || op == "verifyBackup" || op == "restoreBackup";
}

bool isToolSyncOp(const std::string &op) {
    return op == "toolJobStatus" || op == "toolJobCancel" || op == "removeBackupArtifact";
}

// `jobId` of an options object in args[0], if it is a string.
std::string jobIdOf(Runtime &rt, const Value &args) {
    if (!args.isObject()) return {};
    auto arr = args.getObject(rt);
    if (!arr.isArray(rt)) return {};
    auto a = arr.getArray(rt);
    if (a.size(rt) < 1) return {};
    auto first = a.getValueAtIndex(rt, 0);
    if (!first.isObject()) return {};
    auto id = first.getObject(rt).getProperty(rt, "jobId");
    return id.isString() ? id.getString(rt).utf8(rt) : std::string();
}

// The job ids are 1–64 characters of [A-Za-z0-9_-] (the FFI refuses others),
// so building the JSON by hand needs no escaping.
bool plainJobId(const std::string &id) {
    if (id.empty() || id.size() > 64) return false;
    for (char c : id) {
        bool ok = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') ||
                  c == '-' || c == '_';
        if (!ok) return false;
    }
    return true;
}

} // namespace

TalaDBToolsHostObject::TalaDBToolsHostObject(std::string databaseDirectory,
                                             std::string backupDirectory,
                                             bool excludeRestoredFromBackup)
    : databaseDirectory_(std::move(databaseDirectory)),
      backupDirectory_(std::move(backupDirectory)),
      excludeRestoredFromBackup_(excludeRestoredFromBackup) {}

TalaDBToolsHostObject::~TalaDBToolsHostObject() {
    // A destructor must not throw, and has nobody to report to. Cancelling a
    // finished job is a no-op that returns false.
    std::vector<std::string> ids;
    {
        std::lock_guard<std::mutex> lock(jobsMutex_);
        ids.swap(jobIds_);
    }
    for (const auto &id : ids) {
        std::string args = "[\"" + id + "\"]";
        char *out = taladb_call(nullptr, "toolJobCancel", args.c_str());
        if (out) taladb_free_string(out);
    }
}

namespace {

// Whether the FFI still knows a job id: its job is running. The FFI registers
// an id synchronously when the job starts (on this thread) and forgets it when
// the job ends, so "unknown" means ended or never started.
bool jobRunning(const std::string &id) {
    std::string args = "[\"" + id + "\"]";
    char *out = taladb_call(nullptr, "toolJobStatus", args.c_str());
    if (!out) return true; // Unknown answer: keep it, so teardown still cancels.
    bool ended = std::string(out).find("\"state\":\"unknown\"") != std::string::npos;
    taladb_free_string(out);
    return !ended;
}

} // namespace

void TalaDBToolsHostObject::remember(const std::string &jobId) {
    if (!plainJobId(jobId)) return;
    std::lock_guard<std::mutex> lock(jobsMutex_);
    // Bounded. When full, forget the ids of jobs that have ended; a running
    // job's id is never dropped, so teardown always cancels every running job
    // (a long restore outlives any number of short jobs after it). The FFI
    // runs at most 16 at once, so this always frees room; dropping the oldest
    // remains only as a backstop.
    if (jobIds_.size() >= 64) {
        jobIds_.erase(std::remove_if(jobIds_.begin(), jobIds_.end(),
                                     [](const std::string &id) { return !jobRunning(id); }),
                      jobIds_.end());
        if (jobIds_.size() >= 64) jobIds_.erase(jobIds_.begin());
    }
    jobIds_.push_back(jobId);
}

void TalaDBToolsHostObject::install(Runtime &rt, const std::string &databaseDirectory,
                                    const std::string &backupDirectory,
                                    bool excludeRestoredFromBackup) {
    auto host = std::make_shared<TalaDBToolsHostObject>(databaseDirectory, backupDirectory,
                                                        excludeRestoredFromBackup);
    rt.global().setProperty(rt, "__TalaDBTools__", Object::createFromHostObject(rt, host));
}

std::vector<PropNameID> TalaDBToolsHostObject::getPropertyNames(Runtime &rt) {
    std::vector<PropNameID> result;
    for (const char *n : {"callAsync", "call", "databaseDirectory", "backupDirectory"}) {
        result.push_back(PropNameID::forAscii(rt, n));
    }
    return result;
}

Value TalaDBToolsHostObject::get(Runtime &rt, const PropNameID &propName) {
    auto name = propName.utf8(rt);
    auto self = shared_from_this();

    if (name == "databaseDirectory") return String::createFromUtf8(rt, databaseDirectory_);
    if (name == "backupDirectory") return String::createFromUtf8(rt, backupDirectory_);

    // callAsync(op, args): verify, restore or inspect on the job executor.
    if (name == "callAsync") {
        return Function::createFromHostFunction(rt, PropNameID::forAscii(rt, "callAsync"), 2,
            [self](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "callAsync requires an operation and argument array");
                auto op = cArg(rt, args[0], "operation");
                if (!isToolJobOp(op)) throw JSError(rt, "not a backup tool operation: " + op);
                self->remember(jobIdOf(rt, args[1]));
                auto json = TalaDBHostObject::stringify(rt, args[1]);
                if (op == "restoreBackup" && self->excludeRestoredFromBackup_) {
                    // The platform's policy, applied natively whatever the
                    // caller passed (RB-M4B-06). The options are rebuilt as
                    // plain data from their JSON first, so a toJSON method, an
                    // accessor or a Proxy on the caller's object cannot change
                    // what reaches the FFI; then the flag is set and the JSON
                    // made again.
                    Value plain = TalaDBHostObject::parse(rt, json);
                    wipe(json);
                    if (!plain.isObject() || !plain.getObject(rt).isArray(rt)) {
                        throw JSError(rt, "restoreBackup requires an argument array");
                    }
                    auto list = plain.getObject(rt).getArray(rt);
                    if (list.size(rt) < 1 || !list.getValueAtIndex(rt, 0).isObject()) {
                        throw JSError(rt, "restoreBackup requires an options object");
                    }
                    list.getValueAtIndex(rt, 0).getObject(rt).setProperty(rt, "excludeFromBackup", true);
                    json = TalaDBHostObject::stringify(rt, plain);
                }
                TalaDbJob *job = taladb_call_start(nullptr, op.c_str(), json.c_str());
                wipe(json);
                return TalaDBHostObject::awaitJobAsPromise(rt, job, true);
            });
    }

    // call(op, args): status, cancel, artifact removal. Short; on this thread.
    if (name == "call") {
        return Function::createFromHostFunction(rt, PropNameID::forAscii(rt, "call"), 2,
            [](Runtime &rt, const Value &, const Value *args, size_t count) -> Value {
                if (count < 2) throw JSError(rt, "call requires an operation and argument array");
                auto op = cArg(rt, args[0], "operation");
                if (!isToolSyncOp(op)) throw JSError(rt, "not a backup tool operation: " + op);
                auto json = TalaDBHostObject::stringify(rt, args[1]);
                char *out = taladb_call(nullptr, op.c_str(), json.c_str());
                if (!out) throw ffiError(rt, op.c_str());
                std::string result(out);
                taladb_free_string(out);
                return TalaDBHostObject::parse(rt, result);
            });
    }

    return Value::undefined();
}

} // namespace taladb

