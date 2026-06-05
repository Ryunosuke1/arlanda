// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import "forge-std/Test.sol";
import {ZksyncFlashArb} from "../src/ZksyncFlashArb.sol";

/// Minimal ERC20 with mint (test-only).
contract MockERC20 {
    string public name;
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;
    constructor(string memory _n) { name = _n; }
    function mint(address to, uint256 amt) external { balanceOf[to] += amt; }
    function transfer(address to, uint256 amt) external returns (bool) {
        balanceOf[msg.sender] -= amt; balanceOf[to] += amt; return true;
    }
    function approve(address s, uint256 amt) external returns (bool) { allowance[msg.sender][s] = amt; return true; }
    function transferFrom(address f, address t, uint256 amt) external returns (bool) {
        allowance[f][msg.sender] -= amt; balanceOf[f] -= amt; balanceOf[t] += amt; return true;
    }
}

/// Faithful UniswapV2 pair: getReserves()/token0()/swap() with the canonical 0.3%
/// constant-product invariant. If the caller's `amountOut` is even one wei too high,
/// the K-check reverts — so this actually validates ZksyncFlashArb's swap math.
contract MockV2Pair {
    address public token0;
    address public token1;
    uint112 private reserve0;
    uint112 private reserve1;

    constructor(address t0, address t1) { token0 = t0; token1 = t1; }
    function getReserves() external view returns (uint112, uint112, uint32) { return (reserve0, reserve1, 0); }
    function sync() external {
        reserve0 = uint112(MockERC20(token0).balanceOf(address(this)));
        reserve1 = uint112(MockERC20(token1).balanceOf(address(this)));
    }

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata) external {
        require(amount0Out > 0 || amount1Out > 0, "INSUFFICIENT_OUTPUT");
        uint112 _r0 = reserve0; uint112 _r1 = reserve1;
        require(amount0Out < _r0 && amount1Out < _r1, "INSUFFICIENT_LIQUIDITY");
        if (amount0Out > 0) MockERC20(token0).transfer(to, amount0Out);
        if (amount1Out > 0) MockERC20(token1).transfer(to, amount1Out);
        uint256 b0 = MockERC20(token0).balanceOf(address(this));
        uint256 b1 = MockERC20(token1).balanceOf(address(this));
        uint256 in0 = b0 > _r0 - amount0Out ? b0 - (_r0 - amount0Out) : 0;
        uint256 in1 = b1 > _r1 - amount1Out ? b1 - (_r1 - amount1Out) : 0;
        require(in0 > 0 || in1 > 0, "INSUFFICIENT_INPUT");
        // 0.3% fee invariant: (b*1000 - in*3) product must not shrink.
        uint256 b0adj = b0 * 1000 - in0 * 3;
        uint256 b1adj = b1 * 1000 - in1 * 3;
        require(b0adj * b1adj >= uint256(_r0) * uint256(_r1) * 1_000_000, "K");
        reserve0 = uint112(b0); reserve1 = uint112(b1);
    }
}

/// Aave V3 flashLoanSimple mock: lends `amount`, calls executeOperation with a
/// `premium`, then pulls `amount + premium` back via the approval the receiver set.
/// Reverts (and thus the whole tx reverts) if it isn't fully repaid.
contract MockAavePool {
    uint256 public premiumBps = 5; // 0.05%
    function flashLoanSimple(address receiver, address asset, uint256 amount, bytes calldata params, uint16) external {
        uint256 premium = amount * premiumBps / 10000;
        uint256 before = MockERC20(asset).balanceOf(address(this));
        MockERC20(asset).transfer(receiver, amount);
        bool ok = ZksyncFlashArb(receiver).executeOperation(asset, amount, premium, receiver, params);
        require(ok, "exec returned false");
        MockERC20(asset).transferFrom(receiver, address(this), amount + premium);
        require(MockERC20(asset).balanceOf(address(this)) >= before + premium, "NOT_REPAID");
    }
}

contract ZksyncFlashArbTest is Test {
    MockERC20 weth;
    MockERC20 tkn;     // a mid token (stands in for USD+/zkCasino)
    MockAavePool pool;
    ZksyncFlashArb arb;

    function setUp() public {
        weth = new MockERC20("WETH");
        tkn = new MockERC20("TKN");
        pool = new MockAavePool();
        arb = new ZksyncFlashArb(address(pool));
        // fund the flash lender with WETH
        weth.mint(address(pool), 1_000_000 ether);
    }

    function _pair(MockERC20 a, MockERC20 b, uint256 ra, uint256 rb) internal returns (MockV2Pair p) {
        p = new MockV2Pair(address(a), address(b));
        a.mint(address(p), ra);
        b.mint(address(p), rb);
        p.sync();
    }

    /// A real arb: TKN is cheap on A and dear on B. Flash WETH, WETH->TKN->WETH,
    /// repay Aave + premium, keep the rest. Asserts capture + full repayment.
    function test_profitable_cycle_captures_and_repays() public {
        // A: 1 WETH ~ 1.2 TKN (TKN cheap); B: 1.2 TKN ~ much WETH (TKN dear).
        MockV2Pair a = _pair(weth, tkn, 1000 ether, 1200 ether);
        MockV2Pair b = _pair(tkn, weth, 1000 ether, 1200 ether);

        ZksyncFlashArb.Hop[] memory hops = new ZksyncFlashArb.Hop[](2);
        hops[0] = ZksyncFlashArb.Hop(address(a), address(weth), address(tkn), 30);
        hops[1] = ZksyncFlashArb.Hop(address(b), address(tkn), address(weth), 30);

        uint256 lenderBefore = weth.balanceOf(address(pool));
        arb.run(address(weth), 10 ether, hops, 0);

        uint256 profit = weth.balanceOf(address(arb));
        uint256 premium = 10 ether * 5 / 10000;
        assertGt(profit, 0, "should capture profit");
        // lender made whole + premium
        assertEq(weth.balanceOf(address(pool)), lenderBefore + premium, "lender repaid + premium");
        emit log_named_decimal_uint("captured profit (WETH)", profit, 18);
    }

    /// No dislocation (both pools at parity): the round trip loses 2x fee + premium,
    /// so the cycle can't repay the flash and the whole tx MUST revert (fail-closed).
    function test_unprofitable_reverts_fail_closed() public {
        MockV2Pair a = _pair(weth, tkn, 1000 ether, 1000 ether);
        MockV2Pair b = _pair(tkn, weth, 1000 ether, 1000 ether);

        ZksyncFlashArb.Hop[] memory hops = new ZksyncFlashArb.Hop[](2);
        hops[0] = ZksyncFlashArb.Hop(address(a), address(weth), address(tkn), 30);
        hops[1] = ZksyncFlashArb.Hop(address(b), address(tkn), address(weth), 30);

        vm.expectRevert(); // NotProfitable -> Aave repay fails -> tx reverts
        arb.run(address(weth), 10 ether, hops, 0);
        assertEq(weth.balanceOf(address(arb)), 0, "no funds stranded after revert");
    }

    /// Profitable, but below the minProfit floor → must revert (operator safety knob).
    function test_minProfit_guard_reverts() public {
        MockV2Pair a = _pair(weth, tkn, 1000 ether, 1200 ether);
        MockV2Pair b = _pair(tkn, weth, 1000 ether, 1200 ether);
        ZksyncFlashArb.Hop[] memory hops = new ZksyncFlashArb.Hop[](2);
        hops[0] = ZksyncFlashArb.Hop(address(a), address(weth), address(tkn), 30);
        hops[1] = ZksyncFlashArb.Hop(address(b), address(tkn), address(weth), 30);
        vm.expectRevert(ZksyncFlashArb.NotProfitable.selector);
        arb.run(address(weth), 10 ether, hops, 1_000_000 ether); // absurd floor
    }

    /// Only the owner may trigger.
    function test_only_owner() public {
        ZksyncFlashArb.Hop[] memory hops = new ZksyncFlashArb.Hop[](0);
        vm.prank(address(0xBEEF));
        vm.expectRevert(ZksyncFlashArb.NotOwner.selector);
        arb.run(address(weth), 1 ether, hops, 0);
    }

    /// executeOperation can only be called by the Aave pool.
    function test_executeOperation_only_pool() public {
        ZksyncFlashArb.Hop[] memory hops = new ZksyncFlashArb.Hop[](0);
        bytes memory params = abi.encode(hops, uint256(0));
        vm.expectRevert(ZksyncFlashArb.NotPool.selector);
        arb.executeOperation(address(weth), 1 ether, 0, address(arb), params);
    }
}

/// FORK test against the REAL Aave V3 Pool. ZksyncFlashArb is chain-agnostic
/// (UniV2 legs + Aave flashLoanSimple), so its external integration is verified on
/// an Ethereum fork (revm can run it; revm can't run ZKsync's zkEVM bytecode — that
/// needs foundry-zksync). The cycle uses controlled pools holding REAL WETH so the
/// arb is deterministic, while the flash loan + premium + repayment go through the
/// ACTUAL Aave V3 Pool contract. Runs only when ETH_RPC_URL is set.
contract ZksyncFlashArbForkTest is Test {
    address constant AAVE = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2; // Aave V3 Pool (Ethereum)
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;

    function test_fork_real_aave_flash() public {
        string memory rpc = vm.envOr("ETH_RPC_URL", string(""));
        if (bytes(rpc).length == 0) {
            emit log("ETH_RPC_URL not set -> skipping real-Aave fork test");
            return;
        }
        vm.createSelectFork(rpc);

        MockERC20 tkn = new MockERC20("TKN");
        ZksyncFlashArb arb = new ZksyncFlashArb(AAVE);

        // Controlled pools holding REAL WETH (via deal) + mock TKN, with a dislocation.
        MockV2Pair a = new MockV2Pair(WETH, address(tkn));
        deal(WETH, address(a), 1000 ether);
        tkn.mint(address(a), 1200 ether);
        a.sync();
        MockV2Pair b = new MockV2Pair(address(tkn), WETH);
        tkn.mint(address(b), 1000 ether);
        deal(WETH, address(b), 1200 ether);
        b.sync();

        ZksyncFlashArb.Hop[] memory hops = new ZksyncFlashArb.Hop[](2);
        hops[0] = ZksyncFlashArb.Hop(address(a), WETH, address(tkn), 30);
        hops[1] = ZksyncFlashArb.Hop(address(b), address(tkn), WETH, 30);

        // borrow 5 real WETH from Aave, run the cycle, repay flash + premium.
        arb.run(WETH, 5 ether, hops, 0);

        uint256 profit = MockERC20(WETH).balanceOf(address(arb));
        assertGt(profit, 0, "profit captured through the REAL Aave V3 flash loan");
        emit log_named_decimal_uint("fork profit (real WETH) via real Aave flash", profit, 18);
    }
}

/// ZKsync-fork test — runs ONLY under foundry-zksync (`forge test --zksync`), which
/// executes the actual EraVM. Forks ZKsync Era, borrows real WETH from the REAL ZKsync
/// Aave V3 Pool, and runs the cycle through controlled pools holding real ZKsync WETH.
/// Verifies the contract on the genuine ZKsync VM + chain state + Aave deployment.
/// Set ZKSYNC_RPC_URL.
contract ZksyncFlashArbZkForkTest is Test {
    address constant AAVE = 0x78e30497a3c7527d953c6B1E3541b021A98Ac43c; // Aave V3 Pool (ZKsync Era)
    address constant WETH = 0x5AEa5775959fBC2557Cc8789bC1bf90A239D9a91; // WETH (ZKsync Era)

    function test_zksync_fork_real_aave() public {
        string memory rpc = vm.envOr("ZKSYNC_RPC_URL", string(""));
        if (bytes(rpc).length == 0) {
            emit log("ZKSYNC_RPC_URL not set -> skipping ZKsync fork test");
            return;
        }
        vm.createSelectFork(rpc);

        MockERC20 tkn = new MockERC20("TKN");
        ZksyncFlashArb arb = new ZksyncFlashArb(AAVE);

        MockV2Pair a = new MockV2Pair(WETH, address(tkn));
        deal(WETH, address(a), 1000 ether);
        tkn.mint(address(a), 1200 ether);
        a.sync();
        MockV2Pair b = new MockV2Pair(address(tkn), WETH);
        tkn.mint(address(b), 1000 ether);
        deal(WETH, address(b), 1200 ether);
        b.sync();

        ZksyncFlashArb.Hop[] memory hops = new ZksyncFlashArb.Hop[](2);
        hops[0] = ZksyncFlashArb.Hop(address(a), WETH, address(tkn), 30);
        hops[1] = ZksyncFlashArb.Hop(address(b), address(tkn), WETH, 30);

        arb.run(WETH, 5 ether, hops, 0);

        uint256 profit = MockERC20(WETH).balanceOf(address(arb));
        assertGt(profit, 0, "profit captured via the REAL ZKsync Aave V3 flash on EraVM");
        emit log_named_decimal_uint("zksync-fork profit (real WETH) via real Aave flash", profit, 18);
    }
}
