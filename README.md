<p align="center"><img src="afterclutch.png" alt="AfterClutch" width="720"></p>

# AfterClutch

Aconteceu algo bom no jogo? Aperte uma tecla e os últimos segundos viram um clipe. Depois é só cortar e mandar no Discord.

### [Baixar o instalador](https://github.com/Limazovisk/afterclutch/releases/latest/download/AfterClutch-Instalador.exe)

Para Windows 10 (versão 2004 ou mais nova) e Windows 11, 64 bits.

## Como instalar

1. Baixe e abra o `AfterClutch-Instalador.exe`.
2. O Windows pode avisar que o programa é desconhecido, porque ele não tem assinatura paga. Clique em **Mais informações** e em **Executar assim mesmo**.
3. Clique em **Instalar**. Tudo o que ele precisa já vem junto, e não pede senha de administrador.

## Como usar

1. Abra o AfterClutch. Ele já começa ligado, esperando um jogo, e mostra um tutorial curto na primeira vez.
2. Pode fechar a janela no X: ele continua perto do relógio.
3. Jogue. Quando acontecer algo bom, aperte **F10**. Aparece um aviso no canto da tela, e o clipe vai para `Vídeos\Clipes` ou para a pasta que você escolher.
4. Abra o clipe no AfterClutch, tire o que não interessa e clique em **Exportar para o Discord**.

A tecla, a duração, a pasta, a qualidade e os sons podem ser trocados em **Configurações**.

## O que ele faz

- Guarda os últimos segundos do jogo, de 10 segundos a 30 minutos, usando pouca memória.
- Grava o jogo, o Discord e o microfone em faixas separadas. O microfone pode gravar só enquanto você segura uma tecla.
- Separa o que tem mais de um: dois jogos abertos, dois microfones, cada navegador e cada Discord podem ter o próprio som, com volume e mudo no mixer e faixa própria no arquivo.
- Se você quiser, grava a tela inteira em vez de só o jogo, com os mesmos sons à sua escolha.
- Se você quiser, grava a webcam junto. Você vê a câmera ao vivo em Configurações e escolhe onde ela aparece. O vídeo salvo já sai com ela. Se preferir decidir depois, grave separada e mude o lugar e o tamanho na hora de cortar.
- Tira pedaços de qualquer parte do clipe, inclusive do meio.
- Junta vários clipes em uma montagem. Dentro do editor, abra a **Galeria**, clique nos clipes, corte cada um e arraste para mudar a ordem.
- Exporta em 20 ou 50 MB, para caber no Discord.
- Grava vídeos normais, do começo ao fim e sem limite de tempo, em **Configurações > Gravar vídeo**. O vídeo começa no seu clique, e os clipes e a live continuam funcionando junto.
- Clipes, gravação e live têm ajustes separados: imagem, qualidade, sons e webcam. Mexer em um não muda nem interrompe os outros.
- Deixa você escolher o que aparece na gravação e na live: o jogo, a tela inteira ou uma janela só. Dá para trocar no meio, sem parar nada.
- Transmite o jogo ao vivo na Twitch, no Kick e no YouTube, em um ou em todos ao mesmo tempo, com prévia da imagem, volume e mudo de cada som e taxa de bits à sua escolha. Os clipes continuam funcionando durante a live.
- Mostra na live os alertas de doação e de seguidor: cole o link do alerta, o mesmo que se usa no OBS, e arraste na prévia. Eles não entram nos clipes nem na gravação.
- Tem um mixer para a live e outro para a gravação, com volumes separados.
- Continua no jogo quando você troca de janela com Alt+Tab, no clipe e na live.
- Avisa quando sai versão nova, se atualiza com um clique, se você quiser, e mostra o que mudou.
- Não envia seus clipes para a internet: eles ficam só no seu PC.

## Bom saber

- Enquanto grava, ele escreve arquivos temporários no disco, cerca de 6 GB por hora em 1080p. Eles se apagam sozinhos: com o clipe em 30 minutos, chegam a uns 3 GB de uma vez.
- Ao gravar a tela inteira, tudo o que aparece no monitor principal entra no clipe, como conversas e notificações.
- Uma gravação em 1080p ocupa cerca de 6 GB por hora. Ela vai para o disco enquanto acontece: se o PC desligar no meio, só os últimos segundos se perdem. Com o disco quase cheio, ela para sozinha e fica salva.
- O microfone e o Discord já vêm ligados nos clipes, na gravação e na live. O tutorial e a página Áudio mostram como desligar nos clipes; nos outros dois, é em **Mixer > Escolher os sons**.
- Em **O que aparece**, jogo e tela inteira ficam guardados; uma janela vale só daquela vez. O som da janela escolhida também entra, menos o do Explorador de Arquivos.
- Os alertas foram testados de verdade só com o StreamElements. Se o seu for de outro site e não aparecer, conte em [Issues](https://github.com/Limazovisk/afterclutch/issues), sem colar o link.
- A webcam vem desligada e só é aberta se você ligar. Ela é novidade e ainda foi pouco testada: se a sua não funcionar, conte em [Issues](https://github.com/Limazovisk/afterclutch/issues).
- A gravação usa a placa de vídeo. Até agora foi testado em placa AMD; em NVIDIA e Intel ainda não.
- Para fechar de vez, clique com o botão direito no ícone perto do relógio.
- Ao desinstalar, seus clipes continuam onde estão.

## Quanto ele pesa

Medido em 31/12/2026, jogando de verdade, em um único PC: Ryzen 7 7800X3D, Radeon RX 7600, 16 GB de memória e Windows 11. Tudo em 1080p a 60 quadros por segundo.

| Situação | Memória em uso | Processador |
| --- | --- | --- |
| RedM, só gravando | 18 a 23 MB (32 MB ao salvar o clipe) | cerca de 0,5% |
| RedM, gravando e ao vivo | 30 a 40 MB em média, pico de 79 MB | 0,6 a 0,9% |
| ROB RUN, gravando e ao vivo | 35 MB em média, pico de 111 MB | cerca de 0,8% |

A primeira linha é de uma versão anterior; as outras duas são da 1.3.0. Os números são do `AfterClutch.exe`, e o processador é a parte usada do PC inteiro. Com a janela do programa aberta, o WebView2 do Windows gasta memória à parte: cerca de 90 MB com ela à vista e, desde a 1.6.0, uns 20 MB com ela atrás de outro programa. O trabalho mais pesado fica com o codificador de vídeo da placa.

Lives feitas no mesmo dia, todas a 60 quadros por segundo e sem cair. As duas primeiras são da versão de teste que virou a 1.3.0, e a última, da que virou a 1.5.0:

| Onde | Jogo | Duração | Envio | Quadros perdidos depois de conectar |
| --- | --- | --- | --- | --- |
| Kick | ROB RUN | 4 min 57 s | 6 Mbps | 1 de 17.814 |
| YouTube | ROB RUN | 5 min 54 s | 9 Mbps | 0 de 21.236 |
| YouTube | RedM | 2 min 31 s | 9 Mbps | 0 de 8.983 |
| YouTube | RedM e depois ROB RUN | 4 min 51 s | 9 Mbps | 4 de 17.393 |
| Twitch, Kick e YouTube juntos | ROB RUN | 5 min 35 s | 6 Mbps em cada | 0 |

- **Gravador de vídeo (1.6.0):** soma de 2 a 3 MB de memória enquanto grava e nada quando está parado.
- **Alertas na live (1.6.0):** com um alerta do StreamElements, de 65 a 107 MB a mais com ele na tela e de 4 a 39 MB entre um e outro. Sem alerta ligado, nada é aberto.
- **Alt+Tab:** foram 20 nas quatro primeiras lives, e o jogo continuou no ar em todos.
- **Clipe durante a live:** 2 minutos do RedM em 1080p60 ficaram com 189 MB, com o som do jogo e o microfone em faixas separadas.

- **FPS do jogo em placa AMD (1.9.0):** em um jogo de teste a 208 quadros por segundo, na RX 7600, guardar clipes tirava cerca de 11 e agora tira cerca de 3. Vale com o jogo ocupando a tela. O ganho é menor com webcam, com a prévia aberta, com clipe e gravação ao mesmo tempo ou com o vídeo em tamanho diferente do da tela. Na live, só a captura ficou mais leve.

Ainda não medimos o FPS e o uso em outras placas AMD, em NVIDIA e Intel ou em PCs mais simples. Se você testar em outro PC, conte o resultado em [Issues](https://github.com/Limazovisk/afterclutch/issues).

## Código aberto e anti-cheat

O código inteiro está aqui, para qualquer pessoa conferir. O que ele faz enquanto você joga:

- Grava a imagem da tela por um recurso do próprio Windows (Desktop Duplication) e o som por outro (WASAPI). Quando outra janela cobre o jogo, ou quando você escolhe mostrar uma janela só, pede ao Windows só a imagem daquela janela (Windows Graphics Capture ou, se esse serviço estiver desligado, PrintWindow) ([código](gravador/src/janela.rs)).
- Pergunta ao Windows o nome e o caminho dos programas abertos, para reconhecer o jogo.
- Só abre a webcam se você ligar essa opção: durante a gravação, e em Configurações enquanto a prévia dela está à vista.
- Não lê nem altera a memória do jogo, não injeta nada nele e não mexe nos arquivos dele.
- Em Configurações > Transmitir, o jogo só vai para os canais que você ligar, e só depois que você clica. Com o jogo minimizado ou fechado, aparece a tela "Já volto", sem som. O teste de conexão, só na Twitch, envia uma imagem inventada. As chaves ficam protegidas pelo Windows, neste PC ([código](gravador/src/chave.rs)).
- Se você adicionar um alerta, a página dele é aberta escondida, só durante a live ou com Configurações > Transmitir à vista. O link dá acesso aos seus alertas, então fica protegido do mesmo jeito que a chave ([código](gravador/src/fontes.rs)).
- Fora isso, só usa a internet para ver, ao abrir a janela, se saiu versão nova nesta página do GitHub, e para baixar o instalador se você mandar ([código](src/atualizar.rs)). O aviso pode ser desligado em Configurações > Inicialização. Nenhum clipe ou ajuste é enviado. A janela é desenhada pelo WebView2, da Microsoft, que faz parte do Windows.

Duas coisas podem chamar a atenção em uma verificação, e é melhor saber antes:

- O aviso de "Clipe salvo" é uma janela por cima do jogo que fica fora das gravações de tela, para não aparecer no seu clipe ([código](gravador/src/notificacao.rs)).
- Se você escolher falar segurando uma tecla, o programa olha se **essa** tecla ou atalho está apertado, e não registra o que você digita ([código](gravador/src/portao.rs)).
- Se você escolher um botão do mouse como atalho, o programa olha só se **esse** botão está apertado ([código](gravador/src/mouse.rs)).

Nenhum anti-cheat aprovou ou avaliou o AfterClutch. Se o seu servidor tem regras sobre programas abertos durante o jogo, pergunte à equipe dele antes.

Para compilar ou entender o código: [DESENVOLVIMENTO.md](DESENVOLVIMENTO.md).

## Licenças

O AfterClutch é distribuído pela [licença MIT](LICENSE).


O instalador inclui o [FFmpeg](https://ffmpeg.org) 9.1 (GPL v3, [código-fonte](https://github.com/FFmpeg/FFmpeg/commit/74e4393595)), montado por [gyan.dev](https://www.gyan.dev/ffmpeg/builds/), e partes do [bufferless](https://github.com/veyzyn/bufferless) (MIT). A captura em placas AMD segue os arquivos públicos do [AMF](https://github.com/GPUOpen-LibrariesAndSDKs/AMF) (MIT). Os textos completos ficam na pasta `licencas` do programa.
