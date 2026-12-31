#![no_std]
mod admin;
mod dispatcher;
mod errors;
mod events;
mod market;
mod math;
mod order;
mod orderbook;
mod pricing;
mod reflector_beam;
mod tests;
mod trade;
mod ttl;

use crate::dispatcher::{Dispatcher, Settlement};
use crate::errors::OrderbookError;
use crate::market::{Config, Market};
use crate::math::{
    check_price, invert_price_ceil, is_dust, mul_div_ceil, try_mul_div_floor, PRECISION,
};
use crate::trade::{Approval, OrderUpdate, TradeStep};
use crate::ttl::{bump_contract, USER_BUMP_DAYS};
use order::{Order, OrderKind, TradeDirection};
use soroban_sdk::{contract, contractimpl, Address, Env, Map, Vec};

#[contract]
pub struct Axis;

#[contractimpl]
impl Axis {
    /// Create new CLOB contract with a given minimum trade size and oracle.
    ///
    /// # Arguments
    ///
    /// * `safety_admin` - Account allowed to freeze the contract and adjust the oracle
    /// * `oracle` - Price oracle contract address
    /// * `min_trade_size` - Minimum trade value in USD with 7 decimals, zero disables the limit
    ///
    /// # Panics
    ///
    /// If the minimum trade size is negative (`InvalidAmount`)
    /// If the oracle is invalid (`InvalidOracleConfig`)
    pub fn __constructor(e: Env, safety_admin: Address, oracle: Address, min_trade_size: i128) {
        market::init(&e, safety_admin, oracle, min_trade_size);
    }

    /// Fetch contract configuration parameters.
    ///
    /// # Returns
    ///
    /// Current contract configuration
    pub fn config(e: Env) -> Config {
        market::config(&e)
    }

    /// Check whether the contract is frozen.
    ///
    /// # Returns
    ///
    /// `true` if contract is frozen (trading and order management operations blocked)
    pub fn frozen(e: Env) -> bool {
        admin::is_frozen(&e)
    }

    /// Fetch market for the asset pair.
    ///
    /// # Arguments
    ///
    /// * `selling` - First market asset
    /// * `buying` - Second market asset
    ///
    /// # Returns
    ///
    /// Market record if the market exists
    pub fn market(e: Env, selling: Address, buying: Address) -> Option<Market> {
        market::load_market(&e, &selling, &buying)
    }

    /// Fetch existing order.
    ///
    /// # Arguments
    ///
    /// * `id` - ID of the order to fetch
    ///
    /// # Returns
    ///
    /// Order fetched from the storage, `None` if it does not exist or has expired
    pub fn order(e: Env, id: u128) -> Option<Order> {
        order::load_live_order(&e, id)
    }

    /// Trade with DEX and create a limit order if the quote was not executed in full.
    ///
    ///  # Arguments
    /// * `direction` - Trade direction: `Sell` or `Buy`
    /// * `kind` - Order type (`Limit`, `Fill`, `FillOrKill`)
    /// * `trader` - Trader address
    /// * `amount` - Amount of `selling` tokens to send for `Sell` orders or target amount of `buying` tokens to acquire for `Buy` orders
    /// * `selling` - Token address sent by trader
    /// * `buying` - Token address received by trader
    /// * `price` - Price limit: minimum `buying` per 1 `selling` for `Sell` orders or maximum `selling` per 1 `buying` for `Buy` orders
    /// * `orders` - Optional list of order IDs to match before creating the order on-chain, filled best price first
    /// * `nonce` - Client-chosen nonce for the id of the order created for the remainder
    /// * `expires` - Expiration timestamp of the order created for the remainder (0 = no
    ///   expiration), checked for `Limit` trades only
    /// * `approve` - Optional allowance granted to the contract before trading, normally on `selling`
    ///
    /// # Returns
    ///
    /// * Amount of sold tokens
    /// * Amount of bought tokens
    /// * ID of the newly created order, if any
    ///
    /// # Panics
    ///
    /// If the contract is frozen
    /// If `amount` is invalid, `price` is out of range, or `selling` equals `buying`
    /// If the trader cannot pay for the fills, or cannot receive `buying`
    /// If the contract cannot hold `buying` on its way to the trader (`IntermediaryCannotReceive`)
    /// If a `FillOrKill` trade cannot be executed in full (`NotFilled`)
    /// If the remainder is not backed by the trader's balance and allowance
    /// If an order with the same id is already on the book (`OrderExists`)
    /// If a `Limit` trade `expires` is set in the past (`InvalidExpiration`)
    /// If a `Limit` trade's market does not exist
    /// If a `Limit` trade sells less than the minimum order value (`OrderSizeTooSmall`)
    /// If neither of the order assets is quoted by the oracle (`AssetsNotVerifiedByOracle`)
    /// If no usable price is cached for the asset it is valued on (`AssetPriceOracleFetchFailed`)
    #[allow(clippy::too_many_arguments)]
    pub fn trade(
        e: Env,
        direction: TradeDirection,
        kind: OrderKind,
        trader: Address,
        amount: i128,
        selling: Address,
        buying: Address,
        price: i128,
        orders: Vec<u128>,
        nonce: u64,
        expires: u64,
        approve: Option<Approval>,
    ) -> (i128, i128, Option<u128>) {
        //need permission from the trader
        trader.require_auth();
        //keep contract alive
        bump_contract(&e, USER_BUMP_DAYS);
        //no trading while the contract is frozen
        admin::require_not_frozen(&e);
        //validate trade parameters
        if amount <= 0 {
            e.panic_with_error(OrderbookError::InvalidAmount);
        }
        check_price(&e, price);
        if selling == buying {
            e.panic_with_error(OrderbookError::InvalidMatch);
        }
        //grant the allowance the trade is paid from
        if let Some(approval) = &approve {
            trade::approve(&e, &trader, approval);
        }
        //verify the expiration, the market and the order size
        if kind == OrderKind::Limit {
            order::check_expires(&e, expires);
            let market = market::load_listed_market(&e, &selling, &buying);
            pricing::enforce_min_order_value(
                &e, &market, &direction, amount, price, &selling, &buying,
            );
        }
        let mut dispatcher = Dispatcher::new(
            &e,
            trader.clone(),
            trader.clone(),
            selling.clone(),
            buying.clone(),
            trader.clone(),
            Settlement::Lenient,
        );
        //match the supplied orders, best price first
        if !orders.is_empty() {
            let orders = orderbook::sort_by_price(&e, &orders, &selling, &buying);
            let max_exec_price = orderbook::get_price_threshold(&e, &direction, price);
            orderbook::match_orders(
                &e,
                &direction,
                amount,
                &selling,
                &buying,
                max_exec_price,
                &orders,
                None,
                &mut dispatcher,
            );
        }
        let filled_of = |sold: i128, bought: i128| match direction {
            TradeDirection::Sell => sold,
            TradeDirection::Buy => bought,
        };
        // sell asset leftover that cannot buy a single unit at the highest order price filled counts as executed and stays with the trader
        // a leftover too large to convert buys far more than a unit, so it is not executed
        let executed = |sold: i128, bought: i128, worst_price: i128| match direction {
            TradeDirection::Sell => {
                sold >= amount
                    || (worst_price > 0
                        && try_mul_div_floor(&e, amount - sold, PRECISION, worst_price) == Some(0))
            }
            TradeDirection::Buy => bought >= amount,
        };
        //FillOrKill does not allow partial execution: fail before moving anything
        if kind == OrderKind::FillOrKill {
            let (sold, bought) = dispatcher.planned();
            if !executed(sold, bought, dispatcher.worst_price()) {
                e.panic_with_error(OrderbookError::NotFilled);
            }
        }
        //settle all fills
        let (sold, bought, worst_price) = dispatcher.settle();
        let filled = filled_of(sold, bought);
        //recheck with what settled: a maker skipped at settlement can leave FillOrKill unexecuted
        if kind == OrderKind::FillOrKill && !executed(sold, bought, worst_price) {
            e.panic_with_error(OrderbookError::NotFilled);
        }
        //return if executed in full or partial execution requested
        if filled >= amount || kind != OrderKind::Limit {
            return (sold, bought, None);
        }
        //not executed in full, need to create a limit order for the remainder
        //orders are always stored in sell-equivalent form
        let (order_amount, order_price) = match direction {
            TradeDirection::Sell => (amount - sold, price),
            TradeDirection::Buy => (
                mul_div_ceil(&e, amount - bought, price, PRECISION),
                invert_price_ceil(&e, price),
            ),
        };
        //a remainder worth less than one unit of the counter asset cannot be filled
        if is_dust(&e, order_amount, order_price) {
            if filled == 0 {
                e.panic_with_error(OrderbookError::OrderSizeTooSmall);
            }
            return (sold, bought, None);
        }
        //the id must be free, the remainder backed by the trader's balance and allowance
        let id = order::order_id(&e, &trader, nonce);
        let replaced = order::require_free(&e, id);
        order::require_backed(&e, &trader, &selling, order_amount);
        order::require_can_receive(&e, &buying, &trader);
        let order = Order {
            id,
            selling,
            buying,
            amount: order_amount,
            owner: trader,
            price: order_price,
            expires,
        };
        order::store_order(&e, &order, replaced);
        (sold, bought, Some(id))
    }

    /// Update the amount, price, or expiration of several orders in place, or remove them.
    /// Orders that no longer exist are skipped; expired orders revived with the new expiration.
    /// A zero amount removes the order, expired ones included. An updated order's entry lifetime is
    /// extended to cover its expiration +1 day. Approvals and removals work in a frozen contract
    /// and on a market without quoted assets.
    ///
    /// # Arguments
    ///
    /// * `trader` - Orders owner
    /// * `updates` - New amount, price, and expiration per order
    /// * `approvals` - Allowances granted to the contract before the backing check; an asset
    ///   without an approval keeps its current allowance
    ///
    /// # Returns
    ///
    /// IDs of the orders updated or removed
    ///
    /// # Panics
    ///
    /// If `trader` does not own an updated order (`NotAuthorized`)
    /// If an `amount` is negative or `price` is out of range
    /// If an `expires` is set in the past (`InvalidExpiration`)
    /// If the new amounts are not backed by the trader's balance and allowance
    /// If an order is below the minimum value
    /// If the contract is frozen and an update changes an order (`Frozen`)
    /// If an update changes an order whose market has no quoted asset (`AssetsNotVerifiedByOracle`)
    /// If no listed market asset has a usable cached price (`AssetPriceOracleFetchFailed`)
    pub fn update(
        e: Env,
        trader: Address,
        updates: Vec<OrderUpdate>,
        approvals: Vec<Approval>,
    ) -> Vec<u128> {
        trader.require_auth();
        bump_contract(&e, USER_BUMP_DAYS);
        //while frozen only approvals and removals go through
        let frozen = admin::is_frozen(&e);
        //grant the allowances the updated orders are backed by
        for approval in approvals.iter() {
            trade::approve(&e, &trader, &approval);
        }
        let mut updated: Vec<u128> = Vec::new(&e);
        let mut seen: Vec<u128> = Vec::new(&e);
        //amount to back per selling asset
        let mut required: Map<Address, i128> = Map::new(&e);
        for update in updates.iter() {
            if seen.contains(update.id) {
                continue; //an id listed twice is processed once
            }
            seen.push_back(update.id);
            //an expired order stays revivable, `check_expires` below keeps the new expiry valid
            let mut existing = match order::load_order(&e, update.id) {
                Some(o) => o,
                None => continue,
            };
            if existing.owner != trader {
                e.panic_with_error(OrderbookError::NotAuthorized);
            }
            //a zero amount removes the order: no price, expiration, market or backing checks
            if update.amount == 0 {
                order::remove_with_mod(&e, &existing);
                updated.push_back(existing.id);
                continue;
            }
            if frozen {
                e.panic_with_error(OrderbookError::Frozen);
            }
            if update.amount < 0 {
                e.panic_with_error(OrderbookError::InvalidAmount);
            }
            check_price(&e, update.price);
            order::check_expires(&e, update.expires);
            if is_dust(&e, update.amount, update.price) {
                e.panic_with_error(OrderbookError::OrderSizeTooSmall);
            }
            //a market without quoted assets takes no new liquidity: its orders can only be removed
            let market = market::load_listed_market(&e, &existing.selling, &existing.buying);
            //stored orders are sell-equivalent
            pricing::enforce_min_order_value(
                &e,
                &market,
                &TradeDirection::Sell,
                update.amount,
                update.price,
                &existing.selling,
                &existing.buying,
            );
            order::require_can_receive(&e, &existing.buying, &trader);
            let total = required.get(existing.selling.clone()).unwrap_or(0) + update.amount;
            required.set(existing.selling.clone(), total);
            order::modify(
                &e,
                &mut existing,
                update.amount,
                update.price,
                update.expires,
            );
            updated.push_back(existing.id);
        }
        for (asset, amount) in required.iter() {
            order::require_backed(&e, &trader, &asset, amount);
        }
        updated
    }

    /// Fill an existing order against matching orders from the orderbook.
    /// Profits from inefficiencies go to the trader.
    ///
    ///  # Arguments
    /// * `trader` - Trader address
    /// * `taker_order_id` - ID of the order that serves as a taker
    /// * `orders` - List of order IDs to match against, filled best price first
    ///
    /// # Returns
    ///
    /// * Amount the taker order sold
    /// * Amount the makers delivered
    /// * Surplus paid to `trader`
    ///
    /// # Panics
    ///
    /// If the contract is frozen
    /// If the taker order does not exist or has expired (`OrderNotFound`)
    /// If the contract cannot hold the bought asset (`IntermediaryCannotReceive`)
    /// If `trader` cannot receive the bought asset (`CannotReceive`)
    pub fn crossfill(
        e: Env,
        trader: Address,
        taker_order_id: u128,
        orders: Vec<u128>,
    ) -> (i128, i128, i128) {
        trader.require_auth();
        bump_contract(&e, USER_BUMP_DAYS);
        admin::require_not_frozen(&e);
        orderbook::cross_orders(&e, &trader, taker_order_id, &orders)
    }

    /// Swap tokens across several markets.
    /// The contract holds the intermediate hop proceeds only within the call.
    ///
    /// # Arguments
    /// * `direction` - Trade direction: `Sell` or `Buy`
    /// * `trader` - Trader address
    /// * `selling` - Token address sent by the trader
    /// * `selling_amount` - Amount of selling tokens to send (`Sell`) or the maximum to spend (`Buy`)
    /// * `buying_amount` - Minimum amount of buying tokens to receive (`Sell`) or the exact amount (`Buy`)
    /// * `path` - Ordered list of the trade route steps
    /// * `approve` - Optional allowance granted to the contract before trading, normally on `selling`
    ///
    /// # Returns
    ///
    /// * Amount of sold tokens
    /// * Amount of bought tokens
    ///
    /// # Panics
    ///
    /// If the contract is frozen
    /// If `path` is empty or an amount is not positive
    /// If the trader cannot receive the last asset of the path (`CannotReceive`)
    /// If the contract cannot hold an asset of the path (`IntermediaryCannotReceive`)
    /// If the route cannot satisfy the selling/buying amount (`NotFilled`)
    /// If the trader cannot pay for the fills
    #[allow(clippy::too_many_arguments)]
    pub fn swap(
        e: Env,
        direction: TradeDirection,
        trader: Address,
        selling: Address,
        selling_amount: i128,
        buying_amount: i128,
        path: Vec<TradeStep>,
        approve: Option<Approval>,
    ) -> (i128, i128) {
        trader.require_auth();
        bump_contract(&e, USER_BUMP_DAYS);
        admin::require_not_frozen(&e);

        let hops = path.len();
        if hops == 0 || selling_amount <= 0 || buying_amount <= 0 {
            e.panic_with_error(OrderbookError::InvalidMatch);
        }
        if let Some(approval) = &approve {
            trade::approve(&e, &trader, approval);
        }

        let axis = e.current_contract_address();
        let dest_asset = path.last_unchecked().asset;
        //the trader gets the last hop's asset with a plain transfer at the end
        order::require_can_receive(&e, &dest_asset, &trader);
        //the route with the orders of every hop sorted by price: hops have no price limit, so an
        //order repriced after the quote must not be filled ahead of the better ones
        let mut sorted: Vec<TradeStep> = Vec::new(&e);
        let mut hop_selling = selling.clone();
        for mut step in path.iter() {
            //every hop's asset passes through the contract: an asset requiring issuer authorization
            //cannot be routed until the issuer authorizes the contract
            if !order::can_receive(&e, &step.asset, &axis) {
                e.panic_with_error(OrderbookError::IntermediaryCannotReceive);
            }
            step.orders = orderbook::sort_by_price(&e, &step.orders, &hop_selling, &step.asset);
            hop_selling = step.asset.clone();
            sorted.push_back(step);
        }
        let path = sorted;
        let sell_asset = |i: u32| {
            if i == 0 {
                selling.clone()
            } else {
                path.get(i - 1).unwrap().asset
            }
        };
        //accept every supplied order regardless of price; slippage is checked on the aggregate
        let no_price_limit = i128::MAX;

        //what a hop yields for `amount` in the given direction, read-only:
        //(sold, bought, highest order price filled)
        let plan_hop = |i: u32, hop_direction: &TradeDirection, amount: i128| {
            let step = path.get(i).unwrap();
            let mut dispatcher = Dispatcher::new(
                &e,
                trader.clone(),
                axis.clone(),
                sell_asset(i),
                step.asset.clone(),
                axis.clone(),
                Settlement::StrictInternal,
            );
            orderbook::match_orders(
                &e,
                hop_direction,
                amount,
                &sell_asset(i),
                &step.asset,
                no_price_limit,
                &step.orders,
                None,
                &mut dispatcher,
            );
            let (sold, bought) = dispatcher.planned();
            (sold, bought, dispatcher.worst_price())
        };
        //the route output to plan for
        let output = match direction {
            //fixed input: what the route yields, each hop selling the previous hop's output
            TradeDirection::Sell => {
                let mut input = selling_amount;
                for i in 0..hops {
                    let (sold, bought, worst_price) = plan_hop(i, &TradeDirection::Sell, input);
                    if bought == 0
                        || try_mul_div_floor(&e, input - sold, PRECISION, worst_price) != Some(0)
                    {
                        e.panic_with_error(OrderbookError::NotFilled);
                    }
                    input = bought;
                }
                if input < buying_amount {
                    e.panic_with_error(OrderbookError::NotFilled);
                }
                input
            }
            //fixed output
            TradeDirection::Buy => buying_amount,
        };
        //exact amounts back to front, (amount to buy, sold, bought) per hop: each hop buys exactly
        //what the next one sells, so no intermediate asset stays in the contract, and the trader
        //keeps any input the route cannot use
        let mut plan: Vec<(i128, i128, i128)> = Vec::new(&e);
        let mut target = output;
        let mut i = hops;
        while i > 0 {
            i -= 1;
            let (sold, bought, _) = plan_hop(i, &TradeDirection::Buy, target);
            if bought != target || sold == 0 {
                e.panic_with_error(OrderbookError::NotFilled);
            }
            plan.push_front((target, sold, bought));
            target = sold;
        }
        if target > selling_amount {
            e.panic_with_error(OrderbookError::NotFilled);
        }

        //execute the plan front to back; the trader pays the first hop, the contract pays the
        //later hops out of what the previous hop delivered and the last hop pays the trader
        let mut total_sold = 0;
        let mut total_bought = 0;
        for i in 0..hops {
            let step = path.get(i).unwrap();
            let (amount, planned_sold, planned_bought) = plan.get(i).unwrap();
            let first = i == 0;
            let last = i == hops - 1;
            let mut dispatcher = Dispatcher::new(
                &e,
                trader.clone(),
                if first { trader.clone() } else { axis.clone() },
                sell_asset(i),
                step.asset.clone(),
                if last { trader.clone() } else { axis.clone() },
                if first {
                    Settlement::Strict
                } else {
                    Settlement::StrictInternal
                },
            );
            orderbook::match_orders(
                &e,
                &TradeDirection::Buy,
                amount,
                &sell_asset(i),
                &step.asset,
                no_price_limit,
                &step.orders,
                None,
                &mut dispatcher,
            );
            let (sold, bought, _) = dispatcher.settle();
            if sold != planned_sold || bought != planned_bought {
                e.panic_with_error(OrderbookError::NotFilled);
            }
            if first {
                total_sold = sold;
            }
            if last {
                total_bought = bought;
            }
        }
        events::emit_swap(&e, selling, dest_asset, trader, total_sold, total_bought);
        (total_sold, total_bought)
    }

    /// Re-check both market assets against the price oracle and cache oracle prices.
    /// A cached price is valid for up to 72 hours. A market without quoted assets stops accepting
    /// new limit orders; its outstanding orders stay cancellable and fillable. The record and the
    /// cached prices are rewritten only when they change.
    ///
    /// # Arguments
    ///
    /// * `selling` - First market asset
    /// * `buying` - Second market asset
    ///
    /// # Returns
    ///
    /// Updated market record, `None` if the market does not exist
    ///
    /// # Panics
    ///
    /// If the contract is frozen
    /// If the oracle cannot be called from the current context (`AssetsNotVerifiedByOracle`)
    pub fn requote(e: Env, selling: Address, buying: Address) -> Option<Market> {
        bump_contract(&e, USER_BUMP_DAYS);
        admin::require_not_frozen(&e);
        let market = market::refresh(&e, &selling, &buying)?;
        pricing::fetch_prices(&e, &market);
        Some(market)
    }

    /// Extend oracle price feeds access for a market, creating the market if it does not exist yet.
    ///
    /// # Arguments
    ///
    /// * `sponsor` - Address paying for the oracle feeds
    /// * `selling` - First market asset
    /// * `buying` - Second market asset
    /// * `amount` - Amount of fee tokens to burn
    ///
    /// # Returns
    ///
    /// New access expiration UNIX timestamps (in seconds) per oracle-listed asset
    ///
    /// # Panics
    ///
    /// If `amount` is invalid
    /// If `selling` equals `buying` (`InvalidMatch`)
    /// If the market does not exist and the amount is below the market listing fee (`InvalidAmount`)
    /// If neither market asset is quoted by the oracle (`AssetsNotVerifiedByOracle`)
    /// If the oracle cannot be called from the current context (`AssetsNotVerifiedByOracle`)
    /// If the contract is frozen
    pub fn subsidize(
        e: Env,
        sponsor: Address,
        selling: Address,
        buying: Address,
        amount: i128,
    ) -> Vec<u64> {
        sponsor.require_auth();
        bump_contract(&e, USER_BUMP_DAYS);
        admin::require_not_frozen(&e);
        if amount <= 0 {
            e.panic_with_error(OrderbookError::InvalidAmount);
        }
        if selling == buying {
            e.panic_with_error(OrderbookError::InvalidMatch);
        }
        market::fund(&e, &sponsor, &selling, &buying, amount)
    }

    /// Toggle freezing the contract. A frozen DEX blocks every trading and order management call.
    ///
    /// # Arguments
    ///
    /// * `blocked` - `true` blocks trading, `false` resumes normal operation
    ///
    /// # Panics
    ///
    /// If the call is not authorized by the safety admin
    pub fn freeze(e: Env, blocked: bool) {
        //only the safety admin operates the emergency switch
        admin::require_safety_admin(&e);
        bump_contract(&e, USER_BUMP_DAYS);
        admin::set_frozen(&e, blocked);
    }

    /// Transfer the safety admin role over to another account.
    ///
    /// # Arguments
    ///
    /// * `new_safety_admin` - Account that takes over the safety admin role
    ///
    /// # Panics
    ///
    /// If the call is not authorized by the current safety admin
    pub fn delegate(e: Env, new_safety_admin: Address) {
        admin::require_safety_admin(&e);
        bump_contract(&e, USER_BUMP_DAYS);
        admin::set_safety_admin(&e, &new_safety_admin);
    }

    /// Point the contract at another price oracle.
    ///
    /// # Arguments
    ///
    /// * `oracle` - Reflector Beam price oracle contract address
    ///
    /// # Panics
    ///
    /// If the call is not authorized by the safety admin
    /// If the oracle quotes prices with too many decimals, or charges no daily fee
    /// (`InvalidOracleConfig`)
    pub fn set_oracle(e: Env, oracle: Address) {
        admin::require_safety_admin(&e);
        bump_contract(&e, USER_BUMP_DAYS);
        admin::set_oracle(&e, &oracle);
    }

    /// Set the protocol minimum trade size.
    ///
    /// # Arguments
    ///
    /// * `minimum` - Minimum trade value in USD with 7 decimals (1 USD = 10_000_000)
    ///
    /// # Panics
    ///
    /// If the call is not authorized by the safety admin
    /// If `minimum` is negative
    pub fn set_floor(e: Env, minimum: i128) {
        admin::require_safety_admin(&e);
        bump_contract(&e, USER_BUMP_DAYS);
        admin::set_min_trade_size(&e, minimum);
    }

    /// Set the days of price feeds a new market must provision.
    ///
    /// # Arguments
    ///
    /// * `days` - Days of price feeds the market listing fee buys
    ///
    /// # Panics
    ///
    /// If the call is not authorized by the safety admin
    /// If `days` exceeds 255 (`InvalidAmount`)
    /// If the oracle charges no daily fee (`InvalidOracleConfig`)
    pub fn set_listing_min_days(e: Env, days: u32) {
        admin::require_safety_admin(&e);
        bump_contract(&e, USER_BUMP_DAYS);
        admin::set_listing_min_days(&e, days);
    }

    /// Set the average expected ledger close time.
    ///
    /// # Arguments
    ///
    /// * `ledger_time` - Ledger close time in seconds
    ///
    /// # Panics
    ///
    /// If the call is not authorized by the safety admin
    /// If `ledger_time` is zero or exceeds 20 seconds (`InvalidAmount`)
    pub fn set_ledger_time(e: Env, ledger_time: u32) {
        admin::require_safety_admin(&e);
        bump_contract(&e, USER_BUMP_DAYS);
        admin::set_ledger_time(&e, ledger_time);
    }
}
