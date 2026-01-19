use anyhow::{Context, Result};
use bitcoin::consensus::encode;
use bitcoin::hashes::Hash;
use bitcoin::key::{CompressedPublicKey, Secp256k1};
use bitcoin::{
    Address, Amount, Network, OutPoint, PrivateKey, ScriptBuf, Sequence, Transaction, TxIn, TxOut,
    Txid, Witness,
};
use clap::{Parser, Subcommand};
use dotenv::dotenv;
use reqwest::Client;
use serde::Deserialize;
use std::env;
use std::str::FromStr;

#[derive(Parser)]
#[command(name = "btc-parallel-txn")]
#[command(about = "A script to execute batch transactions on Bitcoin Testnet")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Batch transaction: Aggregate UTXOs -> Many Outputs (Variable Amounts)
    Batch {
        /// List of recipient outputs in ADDRESS:AMOUNT format (e.g., tb1q...:1000)
        #[arg(long, required = true, num_args = 1..)]
        outputs: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
struct Utxo {
    txid: String,
    vout: u32,
    value: u64,
}

struct Esplora {
    client: Client,
    base_url: String,
}

impl Esplora {
    fn new(base_url: String) -> Self {
        Self {
            client: Client::new(),
            base_url,
        }
    }

    async fn get_utxos(&self, address: &Address) -> Result<Vec<Utxo>> {
        let url = format!("{}/address/{}/utxo", self.base_url, address);
        let utxos = self
            .client
            .get(&url)
            .send()
            .await?
            .json::<Vec<Utxo>>()
            .await?;
        Ok(utxos)
    }

    async fn broadcast(&self, tx: &Transaction) -> Result<Txid> {
        let tx_hex = encode::serialize_hex(tx);
        let url = format!("{}/tx", self.base_url);
        let resp = self.client.post(&url).body(tx_hex).send().await?;
        
        if !resp.status().is_success() {
            let error_text = resp.text().await?;
            anyhow::bail!("Broadcast failed: {}", error_text);
        }

        let txid_str = resp.text().await?;
        Ok(Txid::from_str(&txid_str)?)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    env_logger::init();

    let cli = Cli::parse();

    let private_key_str = env::var("PRIVATE_KEY").context("PRIVATE_KEY must be set")?;
    let esplora_url = env::var("ESPLORA_URL").unwrap_or_else(|_| "https://blockstream.info/testnet/api".to_string());

    let secp = Secp256k1::new();
    let private_key = PrivateKey::from_wif(&private_key_str)?;
    let pubkey = private_key.public_key(&secp);
    let compressed_pk = CompressedPublicKey::try_from(pubkey)
        .map_err(|_| anyhow::anyhow!("Private key must correspond to a compressed public key for SegWit"))?;
    let address = Address::p2wpkh(&compressed_pk, Network::Testnet);

    println!("Wallet Address: {}", address);

    let esplora = Esplora::new(esplora_url);

    match cli.command {
        Commands::Batch { outputs } => {
            let parsed_outputs: Result<Vec<(Address, u64)>> = outputs
                .iter()
                .map(|s| -> Result<(Address, u64)> {
                    let parts: Vec<&str> = s.split(':').collect();
                    if parts.len() != 2 {
                        anyhow::bail!("Invalid output format '{}'. Expected ADDRESS:AMOUNT", s);
                    }
                    let addr_str = parts[0];
                    let amount_str = parts[1];

                    let addr = Address::from_str(addr_str)
                        .map_err(|e| anyhow::anyhow!("Invalid address '{}': {}", addr_str, e))?;
                    
                    let checked_addr = addr.require_network(Network::Testnet)
                         .map_err(|e| anyhow::anyhow!("Address '{}' verification failed: {}", addr_str, e))?;

                    let amount = amount_str.parse::<u64>()
                        .map_err(|e| anyhow::anyhow!("Invalid amount '{}': {}", amount_str, e))?;

                    Ok((checked_addr, amount))
                })
                .collect();
            
            let parsed_outputs = parsed_outputs.context("Failed to parse outputs")?;
            
            batch_transaction(&esplora, &private_key, &address, parsed_outputs).await?;
        }
    }

    Ok(())
}

async fn batch_transaction(
    esplora: &Esplora,
    private_key: &PrivateKey,
    wallet_address: &Address,
    recipients: Vec<(Address, u64)>,
) -> Result<()> {
    println!("Fetching UTXOs...");
    let utxos = esplora.get_utxos(wallet_address).await?;
    
    let count = recipients.len();
    let total_output_amount: u64 = recipients.iter().map(|(_, amt)| amt).sum();
    
    // Estimate fee: ~150 sats/input + ~31 sats/output +overhead
    let estimated_fee_per_input = 150;
    let estimated_fee_per_output = 31;
    let base_overhead = 100;
    
    let mut selected_utxos = Vec::new();
    let mut total_input_value = 0;
    let mut current_fee_estimate = base_overhead + (estimated_fee_per_output * count as u64);

    for utxo in utxos {
        selected_utxos.push(utxo);
        let u = selected_utxos.last().unwrap();
        total_input_value += u.value;
        current_fee_estimate += estimated_fee_per_input;

        if total_input_value >= total_output_amount + current_fee_estimate {
            break;
        }
    }

    if total_input_value < total_output_amount + current_fee_estimate {
        anyhow::bail!(
            "Insufficient funds. Have: {}, Need: {} (incl. est fee: {})",
            total_input_value,
            total_output_amount + current_fee_estimate,
            current_fee_estimate
        );
    }

    println!(
        "Selected {} UTXOs (Total: {}). Creating {} outputs (Total: {}).",
        selected_utxos.len(),
        total_input_value,
        count,
        total_output_amount
    );

    let mut tx_in = Vec::new();
    for utxo in &selected_utxos {
        tx_in.push(TxIn {
            previous_output: OutPoint::new(
                Txid::from_str(&utxo.txid)?,
                utxo.vout,
            ),
            script_sig: ScriptBuf::new(),
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        });
    }

    let mut tx_out = Vec::new();
    
    for (recipient_addr, amount) in &recipients {
        tx_out.push(TxOut {
            value: Amount::from_sat(*amount),
            script_pubkey: recipient_addr.script_pubkey(),
        });
    }

    // Change
    let total_required = total_output_amount + current_fee_estimate;
    let change = total_input_value.saturating_sub(total_required);
    let wallet_spk = wallet_address.script_pubkey();

    if change > 546 {
        tx_out.push(TxOut {
            value: Amount::from_sat(change),
            script_pubkey: wallet_spk.clone(),
        });
    }

    let mut tx = Transaction {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::locktime::absolute::LockTime::ZERO,
        input: tx_in,
        output: tx_out,
    };

    // Sign ALL inputs
    let secp = Secp256k1::new();
    let sighash_type = bitcoin::sighash::EcdsaSighashType::All;
    
    for i in 0..selected_utxos.len() {
        let mut sighasher = bitcoin::sighash::SighashCache::new(&mut tx);
        let utxo = &selected_utxos[i];
        
        let sighash = sighasher.p2wpkh_signature_hash(
            i,
            &wallet_spk,
            Amount::from_sat(utxo.value),
            sighash_type,
        )?;

        let msg = bitcoin::secp256k1::Message::from_digest(sighash.to_byte_array());
        let signature = secp.sign_ecdsa(&msg, &private_key.inner);

        let mut witness = Witness::new();
        witness.push(signature.serialize_der().iter().chain([sighash_type as u8].iter()).cloned().collect::<Vec<u8>>());
        witness.push(private_key.public_key(&secp).inner.serialize());

        tx.input[i].witness = witness;
    }

    println!("Broadcasting batch transaction...");
    let txid = esplora.broadcast(&tx).await?;
    println!("Batch Transaction Sent! TxID: {}", txid);

    Ok(())
}
