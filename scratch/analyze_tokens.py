import json
from collections import Counter

# Common Ethereum Mainnet Token Addresses mapping
TOKEN_MAP = {
    "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2": "WETH",
    "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48": "USDC",
    "0xdac17f958d2ee523a2206206994597c13d831ec7": "USDT",
    "0x6b175474e89094c44da98b954eedeac495271d0f": "DAI",
    "0x2260fac5e5542a773aa44fbcfedf7c193bc2c599": "WBTC",
    "0x7f39c581f595b53c5cb19bd0b3f8da6c935e2ca0": "wstETH",
    "0xae78736cd615f374d3085123a210448e74fc6393": "rETH",
    "0xae7ab96520de3a18e5e111b5eaab095312d7fe84": "stETH",
    "0x5a98fcbea516cf06857215779fd812ca3bef1b32": "LDO",
    "0x1f9840a85d5af5bf1d1762f925bdaddc4201f984": "UNI",
    "0x514910771af9ca656af840dff83e8264ecf986ca": "LINK",
    "0x7fc66500c84a76ad7e9c93437bfc5ac33e2ddae9": "AAVE",
    "0x9f8f72aa9304c8b593d555f12ef6589cc3a579a2": "MKR",
    "0x111111111117dc0aa78b770fa6a738034120c302": "1INCH",
    "0x95ad61b0a150d79219dcf64e1e6cc01f0b64c4ce": "SHIB"
}

def analyze():
    # Load debug_discovery_pools.json
    try:
        with open("debug_discovery_pools.json", "r") as f:
            pools = json.load(f)
    except FileNotFoundError:
        print("debug_discovery_pools.json not found!")
        return

    print(f"Total Pools Discovered: {len(pools)}")

    token_counter = Counter()
    dex_counter = Counter()

    for p in pools:
        dex_counter[p.get("dex_type", "Unknown")] += 1
        for token in p.get("tokens", []):
            token_counter[token.lower()] += 1

    print("\n--- Top 15 Most Prevalent Tokens in Discovered Pools ---")
    print(f"{'Symbol/Address':<45} | {'Count':<6} | {'Percentage':<10}")
    print("-" * 68)
    total_pools = len(pools)
    for addr, count in token_counter.most_common(15):
        symbol = TOKEN_MAP.get(addr, addr)
        pct = (count / total_pools) * 100
        print(f"{symbol:<45} | {count:<6} | {pct:>8.2f}%")

    print("\n--- DEX Pool Count Breakdown ---")
    for dex, count in dex_counter.most_common():
        print(f"{dex:<15}: {count:<4} pools ({count/len(pools)*100:.1f}%)")

if __name__ == "__main__":
    analyze()
