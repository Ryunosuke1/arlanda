// Superchain interop testnet cross-chain cycle leg proof (testnet only).
// OP Sepolia (11155420) <-> Unichain Sepolia (1301), Lagoon interop pair.
// Leg A: SuperchainETHBridge.sendETH OP->Uni, relay on Uni.
// Leg B: sendETH Uni->OP, relay on OP. Roundtrip balance check.
// Note: a relayed interop message cannot call sendETH (docs), so the
// cycle is two initiating txs + two relays, not one atomic tx.
import { createWalletClient, http, publicActions, parseEther, formatEther } from 'viem'
import { privateKeyToAccount } from 'viem/accounts'
import { optimismSepolia, unichainSepolia } from 'viem/chains'
import { walletActionsL2, publicActionsL2 } from '@eth-optimism/viem'

const pk = process.env.PRIVATE_KEY
if (!pk) throw new Error('PRIVATE_KEY env required (testnet wallet only)')
const account = privateKeyToAccount(pk.startsWith('0x') ? pk : '0x' + pk)
console.log('account', account.address)

const BRIDGE = '0x4200000000000000000000000000000000000024'
const abi = [{ type: 'function', name: 'sendETH', stateMutability: 'payable',
  inputs: [{ name: '_to', type: 'address' }, { name: '_chainId', type: 'uint256' }],
  outputs: [{ name: 'msgHash_', type: 'bytes32' }] }]

function client(chain, url) {
  return createWalletClient({ account, chain, transport: http(url) })
    .extend(publicActions).extend(publicActionsL2()).extend(walletActionsL2())
}
const op = client(optimismSepolia, 'https://sepolia.optimism.io')
const uni = client(unichainSepolia, 'https://sepolia.unichain.org')

async function bal(c) { return c.getBalance({ address: account.address }) }
async function leg(src, dst, dstChainId, amount, label) {
  console.log(`\n== ${label}: sendETH ${formatEther(amount)} -> chain ${dstChainId}`)
  const dstBefore = await bal(dst)
  const hash = await src.writeContract({ address: BRIDGE, abi, functionName: 'sendETH',
    args: [account.address, BigInt(dstChainId)], value: amount })
  console.log('initiating tx', hash)
  const receipt = await src.waitForTransactionReceipt({ hash })
  console.log('initiating status', receipt.status, 'block', receipt.blockNumber.toString(), 'gasUsed', receipt.gasUsed.toString())
  // wait briefly for autorelayer, else manual relay (needs dst gas)
  for (let i = 0; i < 12; i++) {
    await new Promise(r => setTimeout(r, 5000))
    const b = await bal(dst)
    if (b > dstBefore) { console.log('autorelayed, dst balance', formatEther(b)); return { hash, relay: 'autorelay' } }
  }
  console.log('no autorelay in 60s, manual relay')
  const msgs = await src.interop.getCrossDomainMessages({ logs: receipt.logs })
  console.log('cross-domain messages', msgs.length)
  const params = await src.interop.buildExecutingMessage({ log: msgs[0].log })
  const relayHash = await dst.interop.relayCrossDomainMessage(params)
  console.log('relay tx', relayHash)
  const rr = await dst.waitForTransactionReceipt({ hash: relayHash })
  console.log('relay status', rr.status, 'gasUsed', rr.gasUsed.toString())
  console.log('dst balance', formatEther(await bal(dst)))
  return { hash, relay: relayHash }
}

const op0 = await bal(op), uni0 = await bal(uni)
console.log('before OP', formatEther(op0), 'UNI', formatEther(uni0))
const amt = parseEther('0.002')
const a = await leg(op, uni, 1301, amt, 'Leg A OP->UNI')
console.log('after A OP', formatEther(await bal(op)), 'UNI', formatEther(await bal(uni)))
const b = await leg(uni, op, 11155420, parseEther('0.001'), 'Leg B UNI->OP')
console.log('after B OP', formatEther(await bal(op)), 'UNI', formatEther(await bal(uni)))
console.log(JSON.stringify({ a, b }, null, 1))
