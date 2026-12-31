//! Calls whose outcome depends on where they are made from.
//!
//! `requote` checks no signature, so another contract can call it. A contract account runs its
//! `__check_auth` while the contract asking for the authorization is still on the call stack, so
//! an account asked to authorize an oracle call can requote a market with the oracle already on
//! the stack. The host then refuses the nested oracle calls with a recoverable error, which
//! `resolve_side` must not read as "not quoted": the requote fails instead of delisting the market.
//!
//! A token call that asks for authorization (`approve`) gives the account the same position: it
//! trades with that token on the call stack, so the host refuses the receive check the way it
//! refuses a token without `authorized`. `can_receive` must read it neither as "can receive" (the
//! account would create an order it cannot be paid for) nor as "cannot" (every maker paid in the
//! token would be flagged with a `skip` event): the trade fails.
extern crate std;

use super::setup::{
    actor, balance, fake_asset_auth_required, fund, list_asset, no_orders, open_market,
    oracle_address, oracle_client, order_update, register_axis, setup_test, store_order, trade,
    try_trade, try_update_one, UNIT_PRICE,
};
use crate::order::{order_id, OrderKind, TradeDirection};
use crate::orderbook::PRECISION;
use crate::reflector_beam::Asset;
use crate::AxisClient;
use soroban_sdk::auth::{Context, CustomAccountInterface};
use soroban_sdk::crypto::Hash;
use soroban_sdk::testutils::Events as _;
use soroban_sdk::xdr::{
    InvokeContractArgs, ScAddress, ScSymbol, ScVal, SorobanAddressCredentials,
    SorobanAuthorizationEntry, SorobanAuthorizedFunction, SorobanAuthorizedInvocation,
    SorobanCredentials, VecM,
};
use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, token, Address, Env,
    IntoVal, TryFromVal, Val, Vec,
};

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HostileError {
    Denied = 1,
}

/// Account contract that requotes a market while it is asked to authorize a call, and approves
/// the call whatever the requote did, so the transaction around it succeeds. Its "signature" is
/// `[axis, base, quote]`
#[contract]
pub struct HostileAccount;

#[contractimpl]
impl HostileAccount {
    /// Error code of the last nested requote, 0 when it succeeded
    pub fn requote_code(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&symbol_short!("code"))
            .unwrap()
    }
}

#[contractimpl]
impl CustomAccountInterface for HostileAccount {
    type Signature = Vec<Address>;
    type Error = HostileError;

    #[allow(non_snake_case)]
    fn __check_auth(
        env: Env,
        _signature_payload: Hash<32>,
        signature: Vec<Address>,
        _auth_contexts: Vec<Context>,
    ) -> Result<(), HostileError> {
        let axis = signature.get(0).ok_or(HostileError::Denied)?;
        let base = signature.get(1).ok_or(HostileError::Denied)?;
        let quote = signature.get(2).ok_or(HostileError::Denied)?;
        let code = match AxisClient::new(&env, &axis).try_requote(&base, &quote) {
            Ok(_) => 0,
            Err(Ok(err)) => err.get_code(),
            Err(Err(_)) => u32::MAX,
        };
        env.storage().instance().set(&symbol_short!("code"), &code);
        Ok(())
    }
}

/// Control vehicle: any contract that asks the account to authorize, without the oracle on the
/// call stack
#[contract]
pub struct Vehicle;

#[contractimpl]
impl Vehicle {
    pub fn poke(_e: Env, account: Address) {
        account.require_auth();
    }
}

/// Whether the host recorded its re-entry refusal during the latest top-level call
fn reentry_refused(e: &Env) -> bool {
    let events = e.host().get_diagnostic_events().unwrap();
    std::format!("{:?}", events).contains("Contract re-entry is not allowed")
}

/// Authorization entry of `account` for `contract.function(args)`, carrying what the account
/// does while it authorizes the call (the market to requote, the trade to make) as its signature
fn auth_entry(
    e: &Env,
    account: &Address,
    contract: &Address,
    function: &str,
    args: Vec<Val>,
    signature: impl IntoVal<Env, Val>,
) -> SorobanAuthorizationEntry {
    let ScVal::Vec(Some(args)) = ScVal::from(args) else {
        panic!("arguments must convert to a vector")
    };
    SorobanAuthorizationEntry {
        credentials: SorobanCredentials::Address(SorobanAddressCredentials {
            address: ScAddress::from(account),
            nonce: 1,
            signature_expiration_ledger: e.ledger().sequence() + 100,
            signature: ScVal::try_from_val(e, &signature.into_val(e)).unwrap(),
        }),
        root_invocation: SorobanAuthorizedInvocation {
            function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                contract_address: ScAddress::from(contract),
                function_name: ScSymbol(function.try_into().unwrap()),
                args: args.0,
            }),
            sub_invocations: VecM::default(),
        },
    }
}

#[test]
fn test_requote_nested_in_an_oracle_call_cannot_delist_the_market() {
    let (e, trader, _issuer, usd, eur) = setup_test();
    let axis = register_axis(&e);
    let client = AxisClient::new(&e, &axis);
    let maker = actor(&e);
    fund(&e, &usd, &axis, &maker, 10_000);
    fund(&e, &eur, &axis, &trader, 10_000);
    let order = store_order(&client, &maker, 1000, &usd, &eur, PRECISION);
    let listed = client.market(&usd, &eur).unwrap();
    assert!(listed.base.listed && listed.quote.listed);

    //the attacker: an account contract with read access to some oracle feed. On Reflector Beam
    //the base asset is readable by everyone, so the access costs nothing there
    let hostile = e.register(HostileAccount, ());
    let feed = Asset::Stellar(usd.clone());
    oracle_client(&e).set_access(&hostile, &feed, &u64::MAX);

    //`lastprice` asks the account to authorize, the account requotes the market from inside
    let target = Vec::from_array(&e, [axis.clone(), usd.clone(), eur.clone()]);
    let args: Vec<Val> = (hostile.clone(), feed.clone()).into_val(&e);
    let oracle = oracle_address(&e);
    e.set_auths(&[auth_entry(&e, &hostile, &oracle, "lastprice", args, target)]);
    oracle_client(&e).lastprice(&hostile, &feed);
    //the host refused the nested oracle calls: the oracle was already on the call stack
    assert!(reentry_refused(&e));
    //no answer from the oracle fails the requote instead of delisting the assets
    assert_eq!(HostileAccountClient::new(&e, &hostile).requote_code(), 721);
    e.mock_all_auths();

    //the market record is untouched and keeps taking new orders and order changes
    assert_eq!(client.market(&usd, &eur).unwrap(), listed);
    let (_, _, id) = trade(
        &client,
        TradeDirection::Sell,
        OrderKind::Limit,
        &trader,
        1000,
        &eur,
        &usd,
        PRECISION * 2,
        &Vec::new(&e),
    );
    assert!(id.is_some());
    assert_eq!(
        try_update_one(&client, &maker, order_update(order, 900, 2 * PRECISION)),
        None
    );
}

#[test]
fn test_requote_nested_in_another_call_checks_the_market() {
    //control: the same attacker code, run while a contract other than the oracle asks it to
    //authorize. The nested requote reaches the oracle and succeeds, so the failure above comes
    //from the oracle being on the call stack, not from requoting inside `__check_auth`
    let (e, _trader, _issuer, usd, eur) = setup_test();
    let axis = register_axis(&e);
    let client = AxisClient::new(&e, &axis);
    let maker = actor(&e);
    fund(&e, &usd, &axis, &maker, 10_000);
    store_order(&client, &maker, 1000, &usd, &eur, PRECISION);

    let hostile = e.register(HostileAccount, ());
    let vehicle = e.register(Vehicle, ());
    let target = Vec::from_array(&e, [axis.clone(), usd.clone(), eur.clone()]);
    let args: Vec<Val> = (hostile.clone(),).into_val(&e);
    e.set_auths(&[auth_entry(&e, &hostile, &vehicle, "poke", args, target)]);
    VehicleClient::new(&e, &vehicle).poke(&hostile);
    assert!(!reentry_refused(&e));
    assert_eq!(HostileAccountClient::new(&e, &hostile).requote_code(), 0);
    e.mock_all_auths();

    let market = client.market(&usd, &eur).unwrap();
    assert!(market.base.listed && market.quote.listed);
}

/// Sell trade an account contract makes while it is asked to authorize a call
#[contracttype]
#[derive(Clone)]
pub struct NestedTrade {
    pub axis: Address,
    pub kind: OrderKind,
    pub amount: i128,
    pub selling: Address,
    pub buying: Address,
    pub orders: Vec<u128>,
    pub nonce: u64,
}

/// Account contract that trades on AXIS from its `__check_auth` and approves the call whatever
/// the trade did. Its "signature" is the trade
#[contract]
pub struct HostileTrader;

#[contractimpl]
impl HostileTrader {
    /// Whether the last nested trade succeeded
    pub fn traded(env: Env) -> bool {
        env.storage().instance().get(&symbol_short!("ok")).unwrap()
    }
}

#[contractimpl]
impl CustomAccountInterface for HostileTrader {
    type Signature = NestedTrade;
    type Error = HostileError;

    #[allow(non_snake_case)]
    fn __check_auth(
        env: Env,
        _signature_payload: Hash<32>,
        order: NestedTrade,
        _auth_contexts: Vec<Context>,
    ) -> Result<(), HostileError> {
        let result = AxisClient::new(&env, &order.axis).try_trade(
            &TradeDirection::Sell,
            &order.kind,
            &env.current_contract_address(),
            &order.amount,
            &order.selling,
            &order.buying,
            &PRECISION,
            &order.orders,
            &order.nonce,
            &0,
            &None,
        );
        env.storage()
            .instance()
            .set(&symbol_short!("ok"), &result.is_ok());
        Ok(())
    }
}

/// Make `nested` from inside `token.approve`, which asks `account` for its authorization. Returns
/// whether the trade succeeded and the number of events AXIS emitted
fn trade_inside_approve(
    e: &Env,
    account: &Address,
    token: &Address,
    nested: NestedTrade,
) -> (bool, usize) {
    let axis = nested.axis.clone();
    let live_until = e.ledger().sequence() + 10;
    let args: Vec<Val> = (account.clone(), account.clone(), 0i128, live_until).into_val(e);
    e.set_auths(&[auth_entry(e, account, token, "approve", args, nested)]);
    token::Client::new(e, token).approve(account, account, &0, &live_until);
    let events = e.events().all().filter_by_contract(&axis).events().len();
    assert!(reentry_refused(e));
    let traded = HostileTraderClient::new(e, account).traded();
    e.mock_all_auths();
    (traded, events)
}

#[test]
fn test_order_nested_in_a_call_of_the_bought_token_is_refused() {
    // the issuer has not authorized the account to hold the asset the order buys
    let (e, _trader, issuer, usd, _eur) = setup_test();
    let regulated = fake_asset_auth_required(&e, &issuer);
    list_asset(&e, &regulated, UNIT_PRICE);
    let axis = register_axis(&e);
    let client = AxisClient::new(&e, &axis);
    open_market(&client, &usd, &regulated);
    let hostile = e.register(HostileTrader, ());
    fund(&e, &usd, &axis, &hostile, 1000);
    let direct = try_trade(
        &client,
        TradeDirection::Sell,
        OrderKind::Limit,
        &hostile,
        100,
        &usd,
        &regulated,
        PRECISION,
        &no_orders(&e),
    );
    assert_eq!(direct, Some(708));

    let nonce = 77;
    let nested = NestedTrade {
        axis: axis.clone(),
        kind: OrderKind::Limit,
        amount: 100,
        selling: usd.clone(),
        buying: regulated.clone(),
        orders: no_orders(&e),
        nonce,
    };
    let (traded, events) = trade_inside_approve(&e, &hostile, &regulated, nested);
    assert!(!traded);
    assert_eq!(events, 0);
    let id = e.as_contract(&axis, || order_id(&e, &hostile, nonce));
    assert!(client.order(&id).is_none());
}

#[test]
fn test_trade_nested_in_a_call_of_the_paid_token_flags_no_maker() {
    // the account holds nothing and lists healthy makers, who can all receive the token on the stack
    let (e, trader, _issuer, usd, eur) = setup_test();
    let axis = register_axis(&e);
    let client = AxisClient::new(&e, &axis);
    let mut orders = Vec::new(&e);
    for _ in 0..3 {
        let maker = actor(&e);
        fund(&e, &eur, &axis, &maker, 100);
        orders.push_back(store_order(&client, &maker, 100, &eur, &usd, PRECISION));
    }
    let hostile = e.register(HostileTrader, ());
    let nested = NestedTrade {
        axis: axis.clone(),
        kind: OrderKind::Fill,
        amount: 300,
        selling: usd.clone(),
        buying: eur.clone(),
        orders: orders.clone(),
        nonce: 1,
    };
    assert_eq!(trade_inside_approve(&e, &hostile, &usd, nested), (false, 0));

    // the makers were healthy all along
    fund(&e, &usd, &axis, &trader, 300);
    let filled = trade(
        &client,
        TradeDirection::Sell,
        OrderKind::Fill,
        &trader,
        300,
        &usd,
        &eur,
        PRECISION,
        &orders,
    );
    assert_eq!(filled, (300, 300, None));
    assert_eq!(balance(&e, &eur, &trader), 300);
}
