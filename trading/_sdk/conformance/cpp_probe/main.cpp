#include "pallas_strategy.hpp"

#include <stdexcept>
#include <string>

namespace {

void on_init(std::string_view line) {
    if (pallas::detail::string_field(line, "msg") != "init") {
        throw std::runtime_error("expected init");
    }
    if (pallas::detail::uint_field(line, "protocol_version") != 2) {
        throw std::runtime_error("expected protocol_version 2");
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

    pallas::Response response;
    response.intents.push_back(std::move(intent));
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
