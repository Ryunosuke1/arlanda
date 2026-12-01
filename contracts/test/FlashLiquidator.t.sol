// SPDX-License-Identifier: MIT
pragma solidity ^0.8.26;

import "forge-std/Test.sol";
import {FlashLiquidator} from "../src/FlashLiquidator.sol";

/// Minimal ERC20 with mint (test-only). Copied from ZksyncFlashArb.t.sol.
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
/// the K-check reverts — so this actually validates FlashLiquidator's swap math.
/// Copied verbatim from ZksyncFlashArb.t.sol.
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

/// Aave V3 flashLoanSimple mock: lends `amount`, calls executeOperation with a `premium`,
/// then pulls `amount + premium` back via the approval the receiver set. Reverts (and thus
/// the whole tx reverts) if it isn't fully repaid. Copied from ZksyncFlashArb.t.sol but
/// retargeted at FlashLiquidator.
contract MockAavePool {
    uint256 public premiumBps = 5; // 0.05%
    function flashLoanSimple(address receiver, address asset, uint256 amount, bytes calldata params, uint16) external {
        uint256 premium = amount * premiumBps / 10000;
        uint256 before = MockERC20(asset).balanceOf(address(this));
        MockERC20(asset).transfer(receiver, amount);
        bool ok = FlashLiquidator(receiver).executeOperation(asset, amount, premium, receiver, params);
        require(ok, "exec returned false");
        MockERC20(asset).transferFrom(receiver, address(this), amount + premium);
        require(MockERC20(asset).balanceOf(address(this)) >= before + premium, "NOT_REPAID");
    }
}

/// Aave-V3-family lending pool mock. On `liquidationCall` it PULLS `debtToCover` of the
/// debt asset from the caller (the approval FlashLiquidator set) and SENDS
/// `debtToCover * (1 + bonusBps/10000)` of collateral back — emulating the liquidation
/// bonus. Must be pre-funded with collateral. `receiveAToken` is ignored (always sends
/// underlying, i.e. the false branch).
contract MockLendingPool {
    uint256 public bonusBps; // e.g. 800 = 8% liquidation bonus
    constructor(uint256 _bonusBps) { bonusBps = _bonusBps; }

    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address /*user*/,
        uint256 debtToCover,
        bool /*receiveAToken*/
    ) external {
        // pull the repaid debt
        MockERC20(debtAsset).transferFrom(msg.sender, address(this), debtToCover);
        // send collateral + bonus
        uint256 collOut = debtToCover * (10000 + bonusBps) / 10000;
        MockERC20(collateralAsset).transfer(msg.sender, collOut);
    }
}

contract FlashLiquidatorTest is Test {
    MockERC20 debt; // flash + debt asset (stands in for WETH/USDC)
    MockERC20 coll; // seized collateral
    MockAavePool flashPool;
    FlashLiquidator liq;

    address constant BORROWER = address(0xB0110);

    function setUp() public {
        debt = new MockERC20("DEBT");
        coll = new MockERC20("COLL");
        flashPool = new MockAavePool();
        liq = new FlashLiquidator(address(flashPool));
        // fund the flash lender with debt asset
        debt.mint(address(flashPool), 1_000_000 ether);
    }

    function _pair(MockERC20 a, MockERC20 b, uint256 ra, uint256 rb) internal returns (MockV2Pair p) {
        p = new MockV2Pair(address(a), address(b));
        a.mint(address(p), ra);
        b.mint(address(p), rb);
        p.sync();
    }

    function _job(
        MockLendingPool lendingPool,
        MockV2Pair pair,
        uint256 debtToCover
    ) internal view returns (FlashLiquidator.Liquidation memory job) {
        job = FlashLiquidator.Liquidation({
            lendingPool: address(lendingPool),
            collateralAsset: address(coll),
            debtAsset: address(debt),
            user: BORROWER,
            debtToCover: debtToCover,
            swapPair: address(pair),
            swapFeeBps: 30
        });
    }

    /// A real liquidation: 8% bonus means 100 debt repaid seizes 108 collateral; collateral
    /// trades ~1:1 vs debt on a deep pool, so dumping it clears the flash + premium with
    /// room to spare. Asserts profit capture + full flash repayment.
    function test_profitable_liquidation_captures_and_repays() public {
        // 8% liquidation bonus.
        MockLendingPool lendingPool = new MockLendingPool(800);
        // collateral <-> debt pool, deep + ~1:1 so the seized collateral sells cleanly.
        MockV2Pair pair = _pair(coll, debt, 100_000 ether, 100_000 ether);
        // pre-fund the lending pool with collateral to hand out.
        coll.mint(address(lendingPool), 1_000_000 ether);

        FlashLiquidator.Liquidation memory job = _job(lendingPool, pair, 100 ether);

        uint256 lenderBefore = debt.balanceOf(address(flashPool));
        liq.run(job, 0);

        uint256 profit = debt.balanceOf(address(liq));
        uint256 premium = 100 ether * 5 / 10000;
        assertGt(profit, 0, "should capture liquidation profit");
        // lender made whole + premium
        assertEq(debt.balanceOf(address(flashPool)), lenderBefore + premium, "flash lender repaid + premium");
        // no collateral stranded — all seized collateral was swapped out
        assertEq(coll.balanceOf(address(liq)), 0, "all seized collateral swapped");
        emit log_named_decimal_uint("captured liquidation profit (DEBT)", profit, 18);
    }

    /// Tiny / zero bonus: the seized collateral, after the 0.3% swap fee + flash premium,
    /// can't cover the flash debt, so the cycle can't repay and the WHOLE tx MUST revert
    /// (fail-closed). Here bonus = 0 → 100 collateral for 100 debt, but the swap fee alone
    /// guarantees proceeds < debt + premium.
    function test_unprofitable_reverts_fail_closed() public {
        MockLendingPool lendingPool = new MockLendingPool(0); // no bonus
        MockV2Pair pair = _pair(coll, debt, 100_000 ether, 100_000 ether);
        coll.mint(address(lendingPool), 1_000_000 ether);

        FlashLiquidator.Liquidation memory job = _job(lendingPool, pair, 100 ether);

        vm.expectRevert(); // NotProfitable -> flash repay never set -> tx reverts
        liq.run(job, 0);
        assertEq(debt.balanceOf(address(liq)), 0, "no debt-asset funds stranded after revert");
        assertEq(coll.balanceOf(address(liq)), 0, "no collateral stranded after revert");
    }

    /// Profitable, but below the minProfit floor → must revert with NotProfitable
    /// (operator safety knob).
    function test_minProfit_guard_reverts() public {
        MockLendingPool lendingPool = new MockLendingPool(800);
        MockV2Pair pair = _pair(coll, debt, 100_000 ether, 100_000 ether);
        coll.mint(address(lendingPool), 1_000_000 ether);

        FlashLiquidator.Liquidation memory job = _job(lendingPool, pair, 100 ether);

        vm.expectRevert(FlashLiquidator.NotProfitable.selector);
        liq.run(job, 1_000_000 ether); // absurd floor
    }

    /// Only the owner may trigger.
    function test_only_owner() public {
        MockLendingPool lendingPool = new MockLendingPool(800);
        MockV2Pair pair = _pair(coll, debt, 100_000 ether, 100_000 ether);
        FlashLiquidator.Liquidation memory job = _job(lendingPool, pair, 1 ether);

        vm.prank(address(0xBEEF));
        vm.expectRevert(FlashLiquidator.NotOwner.selector);
        liq.run(job, 0);
    }

    /// executeOperation can only be called by the (flash) Aave pool.
    function test_executeOperation_only_pool() public {
        MockLendingPool lendingPool = new MockLendingPool(800);
        MockV2Pair pair = _pair(coll, debt, 100_000 ether, 100_000 ether);
        FlashLiquidator.Liquidation memory job = _job(lendingPool, pair, 1 ether);
        bytes memory params = abi.encode(job, uint256(0));

        vm.expectRevert(FlashLiquidator.NotPool.selector);
        liq.executeOperation(address(debt), 1 ether, 0, address(liq), params);
    }

    /// withdraw sweeps stranded tokens to the owner.
    function test_withdraw_to_owner() public {
        debt.mint(address(liq), 5 ether);
        uint256 ownerBefore = debt.balanceOf(address(this));
        liq.withdraw(address(debt), 5 ether);
        assertEq(debt.balanceOf(address(this)), ownerBefore + 5 ether, "owner swept profit");
        assertEq(debt.balanceOf(address(liq)), 0, "contract drained");
    }
}

/// FORK test against the REAL Aave V3 Pool (Ethereum). FlashLiquidator's external
/// integration that needs verifying is the Aave V3 `flashLoanSimple` flash callback; the
/// lending `liquidationCall` is mocked (a real liquidatable position can't be conjured
/// deterministically on a fork). So: flash REAL WETH from the ACTUAL Aave V3 Pool, run the
/// liquidation against a mock lending pool that hands out REAL-WETH-priced collateral, swap
/// through a controlled pool holding REAL WETH, and assert profit. Mirrors
/// ZksyncFlashArbForkTest. Runs only when ETH_RPC_URL is set.
contract FlashLiquidatorForkTest is Test {
    address constant AAVE = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2; // Aave V3 Pool (Ethereum)
    address constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;

    function test_fork_real_aave_flash_liquidation() public {
        string memory rpc = vm.envOr("ETH_RPC_URL", string(""));
        if (bytes(rpc).length == 0) {
            emit log("ETH_RPC_URL not set -> skipping real-Aave fork liquidation test");
            return;
        }
        vm.createSelectFork(rpc);

        // Mock collateral token (stands in for a seized collateral underlying).
        MockERC20 coll = new MockERC20("COLL");
        FlashLiquidator liq = new FlashLiquidator(AAVE);

        // Flash asset = debt asset = REAL WETH.
        // Lending pool mock with 8% bonus, pre-funded with mock collateral.
        MockLendingPool lendingPool = new MockLendingPool(800);
        coll.mint(address(lendingPool), 1_000_000 ether);

        // Controlled swap pool: collateral <-> REAL WETH, deep + ~1:1, holding REAL WETH.
        MockV2Pair pair = new MockV2Pair(address(coll), WETH);
        coll.mint(address(pair), 100_000 ether);
        deal(WETH, address(pair), 100_000 ether);
        pair.sync();

        FlashLiquidator.Liquidation memory job = FlashLiquidator.Liquidation({
            lendingPool: address(lendingPool),
            collateralAsset: address(coll),
            debtAsset: WETH,
            user: address(0xB0110),
            debtToCover: 5 ether, // borrow 5 real WETH from Aave
            swapPair: address(pair),
            swapFeeBps: 30
        });

        liq.run(job, 0);

        uint256 profit = MockERC20(WETH).balanceOf(address(liq));
        assertGt(profit, 0, "profit captured through the REAL Aave V3 flash loan");
        emit log_named_decimal_uint("fork liquidation profit (real WETH) via real Aave flash", profit, 18);
    }
}
