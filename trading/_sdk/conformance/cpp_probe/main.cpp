#include "pallas_strategy.hpp"

#include <stdexcept>
#include <string>

namespace {

void on_init(std::string_view line) {
    if (pallas::detail::string_field(line, "msg") != "init") {
        throw std::runtime_error("expected init");
    }
    if (pallas::detail::uint_field(line, "protocol_version") != pallas::kProtocolVersion) {
        throw std::runtime_error("expected protocol_version 3");
    }
    (void)pallas::detail::array_field(line, "instruments");
    (void)pallas::detail::object_field(line, "parameters");
}

pallas::Response on_event(const pallas::Ctx& ctx, const pallas::Event& event) {
    if (ctx.position_qty.empty() || ctx.equity.empty()) {
        throw std::runtime_error("ctx missing position_qty/equity");
    }
    if (ctx.instruments_json == "[]") {
        throw std::runtime_error("ctx.instruments empty");
    }
    if (ctx.pending_orders_json == "[]") {
        throw std::runtime_error("ctx.pending_orders empty in conformance snapshot");
    }
    for (const char* key : {"id", "remaining_qty", "original_qty", "status",
                            "time_in_force", "reduce_only", "placed_at"}) {
        if (!pallas::detail::value_pos(ctx.pending_orders_json, key)) {
            throw std::runtime_error(std::string("pending order missing ") + key);
        }
    }
    if (!pallas::order_partially_filled(ctx.pending_orders_json)) {
        throw std::runtime_error("expected partially_filled pending order");
    }
    const auto bar = pallas::bar_from_event(event);
    if (!bar) {
        throw std::runtime_error("expected Market.Bar event");
    }
    pallas::Intent intent;
    intent.instrument = ctx.instrument.value_or(pallas::InstrumentRef{"binance", "BTCUSDT"});
    intent.side = "Buy";
    intent.order_type = "StopLimit";
    intent.qty = "0.01";
    intent.price = "40100";
    intent.stop_price = "40000";
    intent.strategy_id = "conformance";
    intent.client_order_id = "probe-1";
    intent.oco_group = "bracket-1";
    intent.time_in_force = "day";
    intent.reduce_only = true;
    intent.leg_group = "probe-legs";

    pallas::CancelIntent cancel;
    cancel.client_order_id = "stale-2";

    pallas::ReplaceIntent replace;
    replace.target_client_order_id =
        pallas::detail::string_field(ctx.pending_orders_json, "client_order_id");
    replace.qty = "0.02";
    replace.price = "40200";

    pallas::ExerciseIntent exercise;
    exercise.instrument = pallas::InstrumentRef{"cboe", "SPY_C500"};
    exercise.qty = "1";

    pallas::Response response;
    response.intents.push_back(std::move(intent));
    response.cancels.push_back(std::move(cancel));
    response.replaces.push_back(std::move(replace));
    response.exercises.push_back(std::move(exercise));
    response.cancel_client_order_ids.push_back("stale-1");
    response.diagnostics_json =
        "{\"sdk\":\"cpp\",\"bar_close\":" + std::to_string(bar->close) + "}";
    return response;
}

pallas::Response on_finish(const pallas::Ctx&) {
    pallas::Response response;
    response.flatten = true;
    response.diagnostics_json = "{\"sdk\":\"cpp\",\"finish\":true}";
    return response;
}

}  // namespace

int main() {
    try {
        pallas::run(on_event, on_init, on_finish);
    } catch (const std::exception& ex) {
        std::cerr << "conformance probe error: " << ex.what() << '\n';
        return 1;
    }
    return 0;
}
